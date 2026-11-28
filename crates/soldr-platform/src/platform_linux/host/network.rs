use std::{
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    ptr,
};

struct InterfaceList(*mut libc::ifaddrs);

impl Drop for InterfaceList {
    fn drop(&mut self) {
        // SAFETY: This is the head returned by a successful getifaddrs call.
        unsafe { libc::freeifaddrs(self.0) };
    }
}

/// Returns the host's IPv4 and IPv6 interface addresses, including loopback.
pub fn interface_addresses() -> io::Result<Vec<IpAddr>> {
    let mut head = ptr::null_mut();
    // SAFETY: head is writable storage for the list pointer.
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if head.is_null() {
        return Ok(Vec::new());
    }
    let list = InterfaceList(head);
    let mut addresses = Vec::new();
    let mut current = list.0;
    // SAFETY: The list owns each entry and its addresses until it is dropped.
    // A non-null ifa_addr points to a sockaddr of the type named by sa_family.
    unsafe {
        while let Some(entry) = current.as_ref() {
            current = entry.ifa_next;
            let Some(address) = entry.ifa_addr.as_ref() else {
                continue;
            };
            match i32::from(address.sa_family) {
                libc::AF_INET => {
                    let address = &*entry.ifa_addr.cast::<libc::sockaddr_in>();
                    let octets = address.sin_addr.s_addr.to_ne_bytes();
                    addresses.push(IpAddr::V4(Ipv4Addr::from(octets)));
                }
                libc::AF_INET6 => {
                    let address = &*entry.ifa_addr.cast::<libc::sockaddr_in6>();
                    addresses.push(IpAddr::V6(Ipv6Addr::from(address.sin6_addr.s6_addr)));
                }
                _ => {}
            }
        }
    }
    Ok(addresses)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interface_addresses_include_loopback() {
        let addresses = interface_addresses().expect("enumerate interface addresses");
        assert!(!addresses.is_empty());
        assert!(addresses.iter().any(IpAddr::is_loopback));
    }
}
