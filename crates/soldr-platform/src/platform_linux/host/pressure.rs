//! Linux host utilization and PSI from procfs.

use super::resources::cgroup_v2_dir_from;
use crate::host::pressure::{CpuTicks, HostPressure, Pressure};
use crate::host::resources::{meminfo_bytes, HostResourceSnapshot, CGROUP_V2_ROOT};
use std::fs;
use std::path::Path;

pub(crate) const PRESSURE_SUPPORTED: bool = true;

pub(crate) fn read_pressure(previous: &mut Option<CpuTicks>) -> Option<HostPressure> {
    let current = fs::read_to_string("/proc/stat")
        .ok()
        .and_then(|stat| cpu_ticks(&stat));
    let last = std::mem::replace(previous, current)?;
    sample_at(
        cpu_percent(last, current?)?,
        Path::new("/proc"),
        Path::new(CGROUP_V2_ROOT),
    )
}

fn sample_at(cpu_busy: f64, proc: &Path, cgroup_root: &Path) -> Option<HostPressure> {
    let cgroup = fs::read_to_string(proc.join("self/cgroup"))
        .ok()
        .and_then(|membership| cgroup_v2_dir_from(&membership, cgroup_root));
    let cgroup_psi = |resource, cpu| {
        let path = cgroup.as_ref()?.join(format!("{resource}.pressure"));
        pressure(&path, cpu)
    };
    let host_psi = |resource, cpu| pressure(&proc.join("pressure").join(resource), cpu);
    let cgroup_memory = cgroup_psi("memory", false);
    let meminfo = fs::read_to_string(proc.join("meminfo")).ok();
    let resources = HostResourceSnapshot::read_admission_memory_at(
        cgroup.as_deref(),
        cgroup_root,
        meminfo.as_deref(),
    );
    let host_total = meminfo.as_deref().and_then(|raw| meminfo_bytes(raw, "MemTotal:"));
    let effective_memory_limit_bytes = match (host_total, resources.cgroup_limit_bytes) {
        (Some(host), Some(cgroup)) => Some(host.min(cgroup)),
        (host, cgroup) => host.or(cgroup),
    };
    let available_bytes = resources.effective_available_memory_bytes();
    Some(HostPressure {
        cpu_busy,
        cpu: cgroup_psi("cpu", true).or_else(|| host_psi("cpu", true))?,
        memory: cgroup_memory.or_else(|| host_psi("memory", false))?,
        io: cgroup_psi("io", false).or_else(|| host_psi("io", false))?,
        cgroup_memory,
        available_bytes,
        effective_memory_limit_bytes,
        available_is_cgroup: available_bytes.is_some()
            && available_bytes == resources.cgroup_memory_remaining_bytes(),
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
    (total > 0 && busy <= total).then(|| 100.0 * busy as f64 / total as f64)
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

    #[test]
    fn reads_cgroup_pressure_and_headroom_with_host_fallback() {
        let fixture = tempfile::tempdir().unwrap();
        let proc = fixture.path().join("proc");
        let root = fixture.path().join("cgroup");
        let cgroup = root.join("job");
        fs::create_dir_all(proc.join("self")).unwrap();
        fs::create_dir_all(proc.join("pressure")).unwrap();
        fs::create_dir_all(&cgroup).unwrap();
        fs::write(proc.join("self/cgroup"), "0::/job\n").unwrap();
        fs::write(proc.join("meminfo"), "MemTotal: 16000 kB\nMemAvailable: 8000 kB\n").unwrap();
        let psi = |some, full| format!("some avg10={some}\nfull avg10={full}\n");
        fs::write(proc.join("pressure/cpu"), psi(1, 0)).unwrap();
        fs::write(proc.join("pressure/memory"), psi(2, 1)).unwrap();
        fs::write(proc.join("pressure/io"), psi(3, 0)).unwrap();
        fs::write(cgroup.join("memory.pressure"), psi(5, 0)).unwrap();
        fs::write(cgroup.join("cpu.pressure"), psi(0, 2)).unwrap();
        fs::write(cgroup.join("memory.current"), "9500").unwrap();
        fs::write(cgroup.join("memory.max"), "10000").unwrap();

        let sample = sample_at(20.0, &proc, &root).unwrap();
        assert_eq!(sample.available_bytes, Some(500));
        assert_eq!(sample.effective_memory_limit_bytes, Some(10000));
        assert!(sample.available_is_cgroup);
        assert_eq!(sample.memory.some, 5.0);
        assert_eq!(sample.memory.full, 0.0);
        assert_eq!(sample.cgroup_memory.unwrap().some, 5.0);
        assert_eq!(sample.cpu.some, 0.0);
        assert_eq!(sample.cpu.full, 2.0);
        assert_eq!(sample.io.some, 3.0);

        fs::write(cgroup.join("memory.max"), "max").unwrap();
        let sample = sample_at(20.0, &proc, &root).unwrap();
        assert_eq!(sample.available_bytes, Some(8192000));
        assert_eq!(sample.effective_memory_limit_bytes, Some(16384000));
        assert!(!sample.available_is_cgroup);

        fs::write(root.join("memory.max"), "90000").unwrap();
        fs::write(root.join("memory.current"), "88000").unwrap();
        let sample = sample_at(20.0, &proc, &root).unwrap();
        assert_eq!(sample.available_bytes, Some(2000));
        assert_eq!(sample.effective_memory_limit_bytes, Some(90000));
    }
}
