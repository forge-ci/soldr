//! Linux host utilization and PSI from procfs.

use crate::host::pressure::{CpuTicks, HostPressure, Pressure};
use std::fs;

pub(crate) const PRESSURE_SUPPORTED: bool = true;

pub(crate) fn read_pressure(previous: &mut Option<CpuTicks>) -> Option<HostPressure> {
    let current = fs::read_to_string("/proc/stat")
        .ok()
        .and_then(|stat| cpu_ticks(&stat));
    let last = std::mem::replace(previous, current)?;
    Some(HostPressure {
        cpu_busy: cpu_percent(last, current?)?,
        cpu: pressure("/proc/pressure/cpu")?,
        memory: pressure("/proc/pressure/memory")?,
        io: pressure("/proc/pressure/io")?,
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

fn pressure(path: &str) -> Option<Pressure> {
    parse_pressure(&fs::read_to_string(path).ok()?, path.ends_with("/cpu"))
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
