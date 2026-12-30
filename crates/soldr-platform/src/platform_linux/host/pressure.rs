//! Linux host utilization and PSI from procfs.

use super::resources::cgroup_v2_dir_from;
use crate::host::pressure::{
    CpuTicks, HostPressure, MemoryBoundary, MemoryHeadroom, Pressure, StallTotals,
};
use crate::host::resources::{meminfo_bytes, HostResourceSnapshot, CGROUP_V2_ROOT};
use std::fs;
use std::path::Path;

pub(crate) const PRESSURE_SUPPORTED: bool = true;

pub(crate) fn read_cpu_ticks() -> Option<CpuTicks> {
    fs::read_to_string("/proc/stat")
        .ok()
        .and_then(|stat| cpu_ticks(&stat))
}

pub(crate) fn read_memory_headroom() -> MemoryHeadroom {
    memory_headroom_at(Path::new("/proc"), Path::new(CGROUP_V2_ROOT))
}

/// Memory PSI for a caller that needs an immediate answer (soldr#4902): the
/// caller's own cgroup hierarchy when it has one, otherwise the host.
pub(crate) fn read_memory_pressure() -> Option<Pressure> {
    memory_pressure_at(Path::new("/proc"), Path::new(CGROUP_V2_ROOT))
}

/// CPU PSI for a caller that needs an immediate answer (soldr#4902): the
/// caller's own cgroup hierarchy (a CFS-throttled container stalls here), else
/// the host.
pub(crate) fn read_cpu_pressure() -> Option<Pressure> {
    cpu_pressure_at(Path::new("/proc"), Path::new(CGROUP_V2_ROOT))
}

/// Cumulative PSI stall time (soldr#4997) of memory, I/O and CPU for the
/// caller's own cgroup, else the host. Deltas of these counters show a brief
/// throttle that the ten-second `avg10` averages smooth away.
pub(crate) fn read_stall_totals() -> Option<StallTotals> {
    stall_totals_at(Path::new("/proc"), Path::new(CGROUP_V2_ROOT))
}

fn stall_totals_at(proc: &Path, cgroup_root: &Path) -> Option<StallTotals> {
    let cgroup = own_cgroup(proc, cgroup_root);
    let read = |resource: &str| {
        let own = cgroup
            .as_deref()
            .map(|dir| dir.join(format!("{resource}.pressure")));
        own.and_then(|path| fs::read_to_string(path).ok())
            .or_else(|| fs::read_to_string(proc.join("pressure").join(resource)).ok())
            .and_then(|raw| parse_stall_totals(&raw))
    };
    Some(StallTotals {
        memory: read("memory")?,
        io: read("io")?,
        cpu: read("cpu")?,
    })
}

/// `(some, full)` cumulative stall microseconds. CPU `full` may be absent on
/// older kernels, in which case it reads as zero.
fn parse_stall_totals(input: &str) -> Option<(u64, u64)> {
    let total = |category: &str| {
        input
            .lines()
            .find(|line| line.split_ascii_whitespace().next() == Some(category))?
            .split_ascii_whitespace()
            .find_map(|field| field.strip_prefix("total=")?.parse::<u64>().ok())
    };
    Some((total("some")?, total("full").unwrap_or(0)))
}

/// Cumulative `(nr_periods, nr_throttled)` of the most-throttled cgroup in the
/// caller's hierarchy (soldr#4937): a child without a quota never throttles
/// itself, its quota-bearing ancestor does.
pub(crate) fn read_cpu_throttle_counters() -> Option<(u64, u64)> {
    cpu_throttle_counters_at(Path::new("/proc"), Path::new(CGROUP_V2_ROOT))
}

/// The tightest `cpu.max` quota, in CPUs, anywhere in the caller's hierarchy.
pub(crate) fn read_cpu_quota_cpus() -> Option<f64> {
    cpu_quota_cpus_at(Path::new("/proc"), Path::new(CGROUP_V2_ROOT))
}

fn own_cgroup(proc: &Path, cgroup_root: &Path) -> Option<std::path::PathBuf> {
    fs::read_to_string(proc.join("self/cgroup"))
        .ok()
        .and_then(|membership| cgroup_v2_dir_from(&membership, cgroup_root))
}

fn cpu_throttle_counters_at(proc: &Path, cgroup_root: &Path) -> Option<(u64, u64)> {
    let cgroup = own_cgroup(proc, cgroup_root)?;
    cgroup
        .ancestors()
        .take_while(|path| path.starts_with(cgroup_root))
        .filter_map(|dir| parse_cpu_stat_throttle(&fs::read_to_string(dir.join("cpu.stat")).ok()?))
        .filter(|(periods, _)| *periods > 0)
        .max_by(|a, b| {
            let share = |(periods, throttled): &(u64, u64)| *throttled as f64 / *periods as f64;
            share(a).total_cmp(&share(b))
        })
}

fn parse_cpu_stat_throttle(stat: &str) -> Option<(u64, u64)> {
    let field = |name: &str| {
        stat.lines()
            .find_map(|line| line.strip_prefix(name)?.trim().parse::<u64>().ok())
    };
    Some((field("nr_periods ")?, field("nr_throttled ")?))
}

fn cpu_quota_cpus_at(proc: &Path, cgroup_root: &Path) -> Option<f64> {
    let cgroup = own_cgroup(proc, cgroup_root)?;
    cgroup
        .ancestors()
        .take_while(|path| path.starts_with(cgroup_root))
        .filter_map(|dir| {
            let raw = fs::read_to_string(dir.join("cpu.max")).ok()?;
            let mut parts = raw.split_whitespace();
            let quota: f64 = parts.next()?.parse().ok()?;
            let period: f64 = parts.next()?.parse().ok()?;
            (quota > 0.0 && period > 0.0).then_some(quota / period)
        })
        .min_by(f64::total_cmp)
}

fn cpu_pressure_at(proc: &Path, cgroup_root: &Path) -> Option<Pressure> {
    let cgroup = fs::read_to_string(proc.join("self/cgroup"))
        .ok()
        .and_then(|membership| cgroup_v2_dir_from(&membership, cgroup_root));
    cgroup_hierarchy_psi(cgroup.as_deref(), cgroup_root, "cpu", true)
        .or_else(|| pressure(&proc.join("pressure/cpu"), true))
}

fn memory_pressure_at(proc: &Path, cgroup_root: &Path) -> Option<Pressure> {
    let cgroup = fs::read_to_string(proc.join("self/cgroup"))
        .ok()
        .and_then(|membership| cgroup_v2_dir_from(&membership, cgroup_root));
    cgroup_hierarchy_psi(cgroup.as_deref(), cgroup_root, "memory", false)
        .or_else(|| pressure(&proc.join("pressure/memory"), false))
}

pub(crate) fn read_pressure(previous: &mut Option<CpuTicks>) -> Option<HostPressure> {
    let current = read_cpu_ticks();
    let last = std::mem::replace(previous, current)?;
    sample_at(
        cpu_percent(last, current?)?,
        Path::new("/proc"),
        Path::new(CGROUP_V2_ROOT),
    )
}

fn memory_headroom_at(proc: &Path, cgroup_root: &Path) -> MemoryHeadroom {
    let cgroup = fs::read_to_string(proc.join("self/cgroup"))
        .ok()
        .and_then(|membership| cgroup_v2_dir_from(&membership, cgroup_root));
    memory_headroom_for(cgroup.as_deref(), proc, cgroup_root)
}

fn memory_headroom_for(cgroup: Option<&Path>, proc: &Path, cgroup_root: &Path) -> MemoryHeadroom {
    let meminfo = fs::read_to_string(proc.join("meminfo")).ok();
    let resources =
        HostResourceSnapshot::read_admission_memory_at(cgroup, cgroup_root, meminfo.as_deref());
    let host_total = meminfo
        .as_deref()
        .and_then(|raw| meminfo_bytes(raw, "MemTotal:"));
    let effective_memory_limit_bytes = match (host_total, resources.cgroup_limit_bytes) {
        (Some(host), Some(cgroup_limit)) => Some(host.min(cgroup_limit)),
        (host, cgroup_limit) => host.or(cgroup_limit),
    };
    let available_bytes = resources.effective_available_memory_bytes();
    let memory_boundary = match resources.cgroup_limit_bytes {
        Some(limit_bytes) if host_total.is_none_or(|host| limit_bytes <= host) => {
            MemoryBoundary::CgroupCapped {
                limit_bytes,
                headroom_bytes: resources.cgroup_headroom(),
            }
        }
        _ => MemoryBoundary::UnboundedHost,
    };
    MemoryHeadroom {
        available_bytes,
        effective_memory_limit_bytes,
        memory_boundary,
    }
}

fn max_pressure(a: Option<Pressure>, b: Option<Pressure>) -> Option<Pressure> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    }
}

fn cgroup_hierarchy_psi(
    cgroup: Option<&Path>,
    cgroup_root: &Path,
    resource: &str,
    cpu: bool,
) -> Option<Pressure> {
    let dir = cgroup?;
    let filename = format!("{resource}.pressure");
    let mut worst: Option<Pressure> = None;
    for ancestor in dir
        .ancestors()
        .take_while(|path| path.starts_with(cgroup_root))
    {
        worst = max_pressure(worst, pressure(&ancestor.join(&filename), cpu));
    }
    worst
}

fn sample_at(cpu_busy: f64, proc: &Path, cgroup_root: &Path) -> Option<HostPressure> {
    let cgroup = fs::read_to_string(proc.join("self/cgroup"))
        .ok()
        .and_then(|membership| cgroup_v2_dir_from(&membership, cgroup_root));
    let host_psi = |resource, cpu| pressure(&proc.join("pressure").join(resource), cpu);
    let cgroup_cpu = cgroup_hierarchy_psi(cgroup.as_deref(), cgroup_root, "cpu", true);
    let cgroup_memory = cgroup_hierarchy_psi(cgroup.as_deref(), cgroup_root, "memory", false);
    let cgroup_io = cgroup_hierarchy_psi(cgroup.as_deref(), cgroup_root, "io", false);
    let headroom = memory_headroom_for(cgroup.as_deref(), proc, cgroup_root);
    Some(HostPressure {
        cpu_busy,
        cpu: max_pressure(cgroup_cpu, host_psi("cpu", true)),
        memory: max_pressure(cgroup_memory, host_psi("memory", false)),
        io: max_pressure(cgroup_io, host_psi("io", false)),
        cgroup_memory,
        available_bytes: headroom.available_bytes,
        effective_memory_limit_bytes: headroom.effective_memory_limit_bytes,
        memory_boundary: headroom.memory_boundary,
        cpu_throttled: None,
    })
}

fn cpu_ticks(stat: &str) -> Option<CpuTicks> {
    let mut fields = stat.lines().next()?.split_ascii_whitespace();
    if fields.next()? != "cpu" {
        return None;
    }
    let mut total = 0_u64;
    let mut busy = 0_u64;
    // Guest and guest_nice are already present in user and nice.
    for index in 0..8 {
        let ticks = fields.next()?.parse::<u64>().ok()?;
        total = total.checked_add(ticks)?;
        if index != 3 && index != 4 && index != 7 {
            busy = busy.checked_add(ticks)?;
        }
    }
    Some((total, busy))
}

fn cpu_percent(last: CpuTicks, now: CpuTicks) -> Option<f64> {
    let total = now.0.checked_sub(last.0)?;
    let busy = now.1.checked_sub(last.1)?;
    if total == 0 || busy > total {
        return None;
    }
    Some(100.0 * busy as f64 / total as f64)
}

fn pressure(path: &Path, cpu: bool) -> Option<Pressure> {
    parse_pressure(&fs::read_to_string(path).ok()?, cpu)
}

fn parse_pressure(input: &str, cpu: bool) -> Option<Pressure> {
    let get = |category| {
        let line = input
            .lines()
            .find(|line| line.split_ascii_whitespace().next() == Some(category))?;
        let value = line
            .split_ascii_whitespace()
            .find_map(|field| field.strip_prefix("avg10="))?;
        value
            .parse::<f64>()
            .ok()
            .filter(|value| (0.0..=100.0).contains(value))
    };
    Some(Pressure {
        some: get("some")?,
        // System-wide CPU full was introduced in Linux 5.13.
        full: if cpu && !input.lines().any(|line| line.starts_with("full ")) {
            0.0
        } else {
            get("full")?
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proc_samples_include_nice_and_exclude_io_wait_and_duplicate_guest_ticks() {
        let old = cpu_ticks("cpu 100 20 40 700 100 2 3 0 8 5").unwrap();
        let new = cpu_ticks("cpu 101 35 44 777 103 2 3 0 9 6").unwrap();
        assert_eq!(cpu_percent(old, new), Some(20.0));
        assert_eq!(cpu_percent(old, old), None);
    }

    #[test]
    fn stall_totals_read_the_cumulative_microsecond_counters() {
        let sample =
            "some avg10=17.82 avg60=3.00 total=300\nfull avg10=0.21 avg60=0.30 total=101\n";
        assert_eq!(parse_stall_totals(sample), Some((300, 101)));
        let old_cpu = "some avg10=1.00 avg60=1.00 total=77\n";
        assert_eq!(parse_stall_totals(old_cpu), Some((77, 0)));
        assert_eq!(parse_stall_totals("full avg10=0 total=5"), None);
    }

    #[test]
    fn pressure_uses_avg10_and_accepts_older_cpu_psi() {
        let sample =
            "some avg10=17.82 avg60=3.00 total=300\nfull avg10=0.21 avg60=0.30 total=101\n";
        let value = parse_pressure(sample, false).unwrap();
        assert_eq!(value.some, 17.82);
        assert_eq!(value.full, 0.21);
        assert!(parse_pressure(sample.lines().next().unwrap(), false).is_none());
        assert_eq!(
            parse_pressure(sample.lines().next().unwrap(), true)
                .unwrap()
                .full,
            0.0
        );
    }
}

#[cfg(test)]
mod cgroup_tests {
    use super::*;

    fn setup_fixture() -> (
        kernal_api::fs::TemporaryDirectory,
        std::path::PathBuf,
        std::path::PathBuf,
    ) {
        let fixture = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let proc = fixture.path().join("proc");
        let root = fixture.path().join("cgroup");
        let cgroup = root.join("slice/job");
        fs::create_dir_all(proc.join("self")).unwrap();
        fs::create_dir_all(proc.join("pressure")).unwrap();
        fs::create_dir_all(&cgroup).unwrap();
        fs::write(proc.join("self/cgroup"), "0::/slice/job\n").unwrap();
        fs::write(
            proc.join("meminfo"),
            "MemTotal: 16000 kB\nMemAvailable: 8000 kB\n",
        )
        .unwrap();
        let psi = |some, full| format!("some avg10={some}\nfull avg10={full}\n");
        fs::write(proc.join("pressure/cpu"), psi(1, 0)).unwrap();
        fs::write(proc.join("pressure/memory"), psi(2, 1)).unwrap();
        fs::write(proc.join("pressure/io"), psi(3, 0)).unwrap();
        (fixture, proc, root)
    }

    #[test]
    fn unbounded_cache_heavy_host_uses_memavailable() {
        const GIB: u64 = 1024 * 1024 * 1024;
        let (_fixture, proc, root) = setup_fixture();
        fs::write(
            proc.join("meminfo"),
            format!(
                "MemTotal: {} kB\nMemFree: {} kB\nMemAvailable: {} kB\n",
                251 * GIB / 1024,
                6 * GIB / 1024,
                206 * GIB / 1024,
            ),
        )
        .unwrap();
        fs::write(
            proc.join("pressure/memory"),
            "some avg10=0.40\nfull avg10=0.00\n",
        )
        .unwrap();
        for (path, current) in [
            (root.clone(), 202 * GIB),
            (root.join("slice"), 138 * GIB),
            (root.join("slice/job"), 38 * GIB),
        ] {
            fs::write(path.join("memory.max"), "max\n").unwrap();
            fs::write(path.join("memory.high"), "max\n").unwrap();
            fs::write(path.join("memory.current"), current.to_string()).unwrap();
            fs::write(
                path.join("memory.pressure"),
                "some avg10=0.40\nfull avg10=0.00\n",
            )
            .unwrap();
        }

        let sampled = sample_at(10.0, &proc, &root).unwrap();
        assert_eq!(sampled.available_bytes, Some(206 * GIB));
        assert_eq!(sampled.effective_memory_limit_bytes, Some(251 * GIB));
        assert!(!sampled.is_cgroup_capped());
        assert_eq!(sampled.cgroup_memory.unwrap().some, 0.4);
    }

    #[test]
    fn memory_pressure_prefers_the_own_cgroup_hierarchy_and_falls_back_to_host() {
        let (_fixture, proc, root) = setup_fixture();
        let cgroup = root.join("slice/job");
        // Host says 2/1; the job's own hierarchy (parent slice) says 9/3.
        fs::write(
            root.join("slice/memory.pressure"),
            "some avg10=9\nfull avg10=3\n",
        )
        .unwrap();
        fs::write(
            cgroup.join("memory.pressure"),
            "some avg10=0\nfull avg10=0\n",
        )
        .unwrap();
        let own = memory_pressure_at(&proc, &root).unwrap();
        assert_eq!((own.some, own.full), (9.0, 3.0));
        // No cgroup membership: the host reading is used.
        fs::write(proc.join("self/cgroup"), "").unwrap();
        let host = memory_pressure_at(&proc, &root).unwrap();
        assert_eq!((host.some, host.full), (2.0, 1.0));
        // No PSI anywhere: unknown, not zero.
        fs::remove_file(proc.join("pressure/memory")).unwrap();
        assert!(memory_pressure_at(&proc, &root).is_none());
    }

    #[test]
    fn cpu_pressure_reads_a_throttled_cgroup_hierarchy_else_the_host() {
        let (_fixture, proc, root) = setup_fixture();
        // A CFS-throttled job container: its own cpu.pressure carries the stall.
        fs::write(
            root.join("slice/job/cpu.pressure"),
            "some avg10=41.5\nfull avg10=6.0\n",
        )
        .unwrap();
        let own = cpu_pressure_at(&proc, &root).unwrap();
        assert_eq!((own.some, own.full), (41.5, 6.0));
        // No cgroup membership: the host reading (1/0 in the fixture).
        fs::write(proc.join("self/cgroup"), "").unwrap();
        let host = cpu_pressure_at(&proc, &root).unwrap();
        assert_eq!((host.some, host.full), (1.0, 0.0));
        fs::remove_file(proc.join("pressure/cpu")).unwrap();
        assert!(cpu_pressure_at(&proc, &root).is_none());
    }

    #[test]
    fn a_job_quota_and_its_throttling_are_read_from_the_cgroup_hierarchy() {
        let (_fixture, proc, root) = setup_fixture();
        assert_eq!(cpu_quota_cpus_at(&proc, &root), None);
        assert_eq!(cpu_throttle_counters_at(&proc, &root), None);
        // The quota sits on the lane slice; the job cgroup below has none.
        fs::write(root.join("slice/cpu.max"), "700000 100000\n").unwrap();
        fs::write(root.join("slice/job/cpu.max"), "max 100000\n").unwrap();
        assert_eq!(cpu_quota_cpus_at(&proc, &root), Some(7.0));
        // A tighter quota below wins.
        fs::write(root.join("slice/job/cpu.max"), "250000 100000\n").unwrap();
        assert_eq!(cpu_quota_cpus_at(&proc, &root), Some(2.5));
        fs::write(
            root.join("slice/cpu.stat"),
            "usage_usec 5\nnr_periods 3372\nnr_throttled 797\nthrottled_usec 360000000\n",
        )
        .unwrap();
        fs::write(
            root.join("slice/job/cpu.stat"),
            "usage_usec 5\nnr_periods 10\nnr_throttled 0\n",
        )
        .unwrap();
        assert_eq!(cpu_throttle_counters_at(&proc, &root), Some((3372, 797)));
    }

    #[test]
    fn reads_worst_of_cgroup_hierarchy_and_host_pressure() {
        let (_fixture, proc, root) = setup_fixture();
        let parent = root.join("slice");
        let cgroup = parent.join("job");
        let psi = |some, full| format!("some avg10={some}\nfull avg10={full}\n");
        fs::write(cgroup.join("memory.pressure"), psi(5, 0)).unwrap();
        fs::write(cgroup.join("cpu.pressure"), psi(0, 2)).unwrap();

        let sample = sample_at(20.0, &proc, &root).unwrap();
        // Worst of host (2, 1) and cgroup (5, 0) preserves both boundaries.
        assert_eq!(sample.memory.unwrap().some, 5.0);
        assert_eq!(sample.memory.unwrap().full, 1.0);
        assert_eq!(sample.cgroup_memory.unwrap().some, 5.0);
        assert_eq!(sample.cgroup_memory.unwrap().full, 0.0);
        assert_eq!(sample.cpu.unwrap().some, 1.0);
        assert_eq!(sample.cpu.unwrap().full, 2.0);
        assert_eq!(sample.io.unwrap().some, 3.0);

        // Parent cgroup PSI is observed even when the leaf cgroup is quiet.
        fs::write(cgroup.join("memory.pressure"), psi(0, 0)).unwrap();
        fs::write(parent.join("memory.pressure"), psi(7, 2)).unwrap();
        let sample = sample_at(20.0, &proc, &root).unwrap();
        assert_eq!(sample.memory.unwrap().some, 7.0);
        assert_eq!(sample.memory.unwrap().full, 2.0);
        assert_eq!(sample.cgroup_memory.unwrap().some, 7.0);
        assert_eq!(sample.cgroup_memory.unwrap().full, 2.0);

        // Quiet cgroup hierarchy must not hide host memory pressure.
        fs::write(parent.join("memory.pressure"), psi(0, 0)).unwrap();
        let sample = sample_at(20.0, &proc, &root).unwrap();
        assert_eq!(sample.memory.unwrap().some, 2.0);
        assert_eq!(sample.memory.unwrap().full, 1.0);
        assert_eq!(sample.cgroup_memory.unwrap().some, 0.0);
    }

    #[test]
    fn cgroup_headroom_excludes_inactive_file_and_honors_memory_high_and_ancestors() {
        let (_fixture, proc, root) = setup_fixture();
        let cgroup = root.join("slice/job");
        fs::write(cgroup.join("memory.current"), "9500").unwrap();
        fs::write(cgroup.join("memory.max"), "10000").unwrap();

        let sample = sample_at(20.0, &proc, &root).unwrap();
        assert_eq!(sample.available_bytes, Some(500));
        assert_eq!(sample.effective_memory_limit_bytes, Some(10000));
        assert!(sample.is_cgroup_capped());

        // Reclaimable inactive_file is excluded from used bytes (soldr#4012).
        fs::write(cgroup.join("memory.stat"), "inactive_file 4000\n").unwrap();
        let sample = sample_at(20.0, &proc, &root).unwrap();
        assert_eq!(sample.available_bytes, Some(4500));
        assert!(sample.is_cgroup_capped());

        // Tighter memory.high governs even when memory.max is unbounded.
        fs::write(cgroup.join("memory.max"), "max").unwrap();
        fs::write(cgroup.join("memory.high"), "8000").unwrap();
        let sample = sample_at(20.0, &proc, &root).unwrap();
        assert_eq!(sample.available_bytes, Some(2500));
        assert_eq!(sample.effective_memory_limit_bytes, Some(8000));
        assert!(sample.is_cgroup_capped());

        // Removing memory.high falls back to host availability when ancestors are unbounded.
        fs::write(cgroup.join("memory.high"), "max").unwrap();
        let sample = sample_at(20.0, &proc, &root).unwrap();
        assert_eq!(sample.available_bytes, Some(8_192_000));
        assert_eq!(sample.effective_memory_limit_bytes, Some(16_384_000));
        assert!(!sample.is_cgroup_capped());

        // Finite parent limit constrains an unbounded leaf cgroup.
        fs::write(root.join("memory.max"), "90000").unwrap();
        fs::write(root.join("memory.current"), "88000").unwrap();
        let sample = sample_at(20.0, &proc, &root).unwrap();
        assert_eq!(sample.available_bytes, Some(2000));
        assert_eq!(sample.effective_memory_limit_bytes, Some(90000));

        let immediate = memory_headroom_at(&proc, &root);
        assert_eq!(immediate.available_bytes, Some(2000));
        assert_eq!(immediate.effective_memory_limit_bytes, Some(90000));
        assert!(immediate.is_cgroup_capped());
    }

    /// RED -> GREEN for soldr#5833 (Adv-6.10): kernels without `/proc/pressure/*`
    /// (`CONFIG_PSI=n` / `psi=0` / restricted containers) must still return a
    /// `HostPressure` carrying `cpu_busy` and memory headroom rather than `None`.
    #[test]
    fn missing_proc_pressure_falls_back_to_memory_headroom_instead_of_none() {
        let (_fixture, proc, root) = setup_fixture();
        fs::remove_dir_all(proc.join("pressure")).unwrap();

        let sample = sample_at(35.0, &proc, &root)
            .expect("missing /proc/pressure/* must not disable headroom sampling");
        assert_eq!(sample.cpu_busy, 35.0);
        assert!(sample.cpu.is_none());
        assert!(sample.memory.is_none());
        assert!(sample.io.is_none());
        assert_eq!(sample.available_bytes, Some(8_192_000));
        assert_eq!(sample.effective_memory_limit_bytes, Some(16_384_000));
    }

    /// RED -> GREEN for soldr#5833 (Adv-6.11): inside a cgroup-capped container
    /// (`memory.max = 32 GiB`, `cgroup_headroom = 20 GiB`) where host
    /// `MemAvailable = 18 GiB` is temporarily tighter than cgroup headroom,
    /// `memory_boundary` must remain `CgroupCapped` rather than flipping to
    /// `UnboundedHost`.
    #[test]
    fn cgroup_capped_boundary_survives_when_host_memavailable_is_tighter() {
        const GIB: u64 = 1024 * 1024 * 1024;
        let (_fixture, proc, root) = setup_fixture();
        let cgroup = root.join("slice/job");
        fs::write(
            proc.join("meminfo"),
            format!(
                "MemTotal: {} kB\nMemAvailable: {} kB\n",
                256 * GIB / 1024,
                18 * GIB / 1024,
            ),
        )
        .unwrap();
        fs::write(cgroup.join("memory.max"), (32 * GIB).to_string()).unwrap();
        fs::write(cgroup.join("memory.current"), (12 * GIB).to_string()).unwrap();

        let sample = sample_at(25.0, &proc, &root).unwrap();
        assert_eq!(sample.available_bytes, Some(18 * GIB));
        assert_eq!(sample.effective_memory_limit_bytes, Some(32 * GIB));
        assert_eq!(
            sample.memory_boundary,
            MemoryBoundary::CgroupCapped {
                limit_bytes: 32 * GIB,
                headroom_bytes: Some(20 * GIB),
            }
        );
        assert!(sample.is_cgroup_capped());
    }
}
