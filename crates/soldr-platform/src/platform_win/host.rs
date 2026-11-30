//! Windows host implementation index.
pub(crate) mod dirs;
pub(crate) mod facts;
pub(crate) mod resources;
pub(crate) mod user;

/// Returns [`std::io::ErrorKind::Unsupported`] on Windows.
pub fn interface_addresses() -> std::io::Result<Vec<std::net::IpAddr>> {
    Err(std::io::ErrorKind::Unsupported.into())
}

pub(crate) const PRESSURE_SUPPORTED: bool = false;

pub(crate) fn read_pressure(
    _previous: &mut Option<crate::host::pressure::CpuTicks>,
) -> Option<crate::host::pressure::HostPressure> {
    None
}
