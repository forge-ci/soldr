//! Windows host implementation index.
pub(crate) mod dirs;
pub(crate) mod facts;
mod pressure;
pub(crate) mod resources;
pub(crate) mod user;

/// Returns [`std::io::ErrorKind::Unsupported`] on Windows.
pub fn interface_addresses() -> std::io::Result<Vec<std::net::IpAddr>> {
    Err(std::io::ErrorKind::Unsupported.into())
}

pub(crate) use pressure::{
    read_cpu_pressure, read_cpu_quota_cpus, read_cpu_throttle_counters, read_cpu_ticks,
    read_memory_headroom, read_memory_pressure, read_pressure, read_stall_totals,
    PRESSURE_SUPPORTED,
};
