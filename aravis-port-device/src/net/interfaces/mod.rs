//! Local IPv4 network interface enumeration, without `unsafe` and without extra crates. See
//! [`interfaces`] for the source on each platform.

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly",
    test
))]
mod bsd;
#[cfg(any(target_os = "linux", target_os = "android", test))]
mod linux;
#[cfg(any(windows, test))]
mod windows;

use std::net::Ipv4Addr;

use aravis_port_core::Result;

/// One IPv4 address of a local network interface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkInterface {
    /// The interface name (`eth0`, `en0`), or `None` where the source doesn't tell: Windows
    /// (`route.exe` lists interfaces by address only), and Linux addresses without a connected
    /// route (loopback, `noprefixroute`).
    pub name: Option<String>,
    pub addr: Ipv4Addr,
    pub netmask: Ipv4Addr,
    /// The directed broadcast address, `None` for /31 and /32 prefixes.
    pub broadcast: Option<Ipv4Addr>,
}

impl NetworkInterface {
    /// An interface whose broadcast address follows from `addr` and `netmask`.
    #[cfg_attr(
        not(any(
            target_os = "linux",
            target_os = "android",
            windows,
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly"
        )),
        allow(dead_code, reason = "no enumeration on this platform")
    )]
    pub(crate) fn new(name: Option<String>, addr: Ipv4Addr, netmask: Ipv4Addr) -> Self {
        Self {
            name,
            addr,
            netmask,
            broadcast: broadcast_for(addr, netmask),
        }
    }

    pub fn is_loopback(&self) -> bool {
        self.addr.is_loopback()
    }

    /// Whether `ip` is in this interface's subnet.
    pub fn contains(&self, ip: Ipv4Addr) -> bool {
        let mask = u32::from(self.netmask);
        u32::from(self.addr) & mask == u32::from(ip) & mask
    }
}

/// The IPv4 addresses of the local network interfaces that are up.
///
/// `std` has no `getifaddrs`, and the other ways to get it (`ioctl(SIOCGIFCONF)`, netlink,
/// `GetAdaptersAddresses`) need FFI. So each platform reads a source that safe `std` can reach:
///
/// - **Linux/Android:** `/proc/net/fib_trie` (the `/32 host LOCAL` entries of its `Local:`
///   table) joined with `/proc/net/route` (each address's connected route gives the interface
///   name and netmask). Plain file reads, no external tool, per network namespace.
/// - **Windows:** the output of `%SystemRoot%\System32\route.exe print -4`. Rows are recognized
///   by their IP-shaped columns, so the display language of the system doesn't matter. Windows
///   addresses have no [`NetworkInterface::name`].
/// - **macOS/BSD:** the output of `/sbin/ifconfig`.
///
/// Anything else is an [`std::io::ErrorKind::Unsupported`] I/O error.
pub fn interfaces() -> Result<Vec<NetworkInterface>> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        linux::interfaces()
    }
    #[cfg(windows)]
    {
        windows::interfaces()
    }
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    {
        bsd::interfaces()
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        windows,
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    )))]
    {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "network interface enumeration is not supported on this platform",
        )
        .into())
    }
}

/// `addr | !netmask`, or `None` for /31 and /32 prefixes, which have no broadcast address.
#[cfg_attr(
    not(any(
        target_os = "linux",
        target_os = "android",
        windows,
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    )),
    allow(dead_code, reason = "no enumeration on this platform")
)]
fn broadcast_for(addr: Ipv4Addr, netmask: Ipv4Addr) -> Option<Ipv4Addr> {
    let mask = u32::from(netmask);
    if mask.count_ones() >= 31 {
        return None;
    }
    Some(Ipv4Addr::from(u32::from(addr) | !mask))
}

/// The netmask of a prefix length; lengths past 32 saturate.
#[cfg(any(target_os = "linux", target_os = "android", test))]
fn prefix_to_mask(len: u32) -> Ipv4Addr {
    match len {
        0 => Ipv4Addr::UNSPECIFIED,
        1..=31 => Ipv4Addr::from(u32::MAX << (32 - len)),
        _ => Ipv4Addr::BROADCAST,
    }
}

#[cfg(any(windows, test))]
fn mask_len(mask: Ipv4Addr) -> u32 {
    u32::from(mask).count_ones()
}

/// An `InvalidData` error for unrecognized interface-listing output.
#[cfg(any(
    target_os = "linux",
    target_os = "android",
    windows,
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly",
    test
))]
fn invalid_data(msg: impl Into<String>) -> aravis_port_core::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, msg.into()).into()
}

/// Run a system tool and return its stdout, failing on a non-zero exit status.
#[cfg(any(
    windows,
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
fn run_tool(mut cmd: std::process::Command) -> Result<String> {
    let output = cmd.stdin(std::process::Stdio::null()).output()?;
    if !output.status.success() {
        return Err(invalid_data(format!(
            "{cmd:?} exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn broadcast_follows_the_netmask() {
        let ip = Ipv4Addr::new(169, 254, 1, 1);
        assert_eq!(
            broadcast_for(ip, Ipv4Addr::new(255, 255, 0, 0)),
            Some(Ipv4Addr::new(169, 254, 255, 255))
        );
        assert_eq!(broadcast_for(ip, Ipv4Addr::new(255, 255, 255, 254)), None);
        assert_eq!(broadcast_for(ip, Ipv4Addr::BROADCAST), None);
    }

    #[test]
    fn prefix_lengths_map_to_masks() {
        assert_eq!(prefix_to_mask(0), Ipv4Addr::UNSPECIFIED);
        assert_eq!(prefix_to_mask(16), Ipv4Addr::new(255, 255, 0, 0));
        assert_eq!(prefix_to_mask(22), Ipv4Addr::new(255, 255, 252, 0));
        assert_eq!(prefix_to_mask(32), Ipv4Addr::BROADCAST);
        assert_eq!(prefix_to_mask(99), Ipv4Addr::BROADCAST);
        assert_eq!(mask_len(prefix_to_mask(22)), 22);
    }

    #[test]
    fn contains_checks_the_subnet() {
        let iface = NetworkInterface::new(
            None,
            Ipv4Addr::new(192, 168, 10, 5),
            Ipv4Addr::new(255, 255, 255, 0),
        );
        assert!(iface.contains(Ipv4Addr::new(192, 168, 10, 200)));
        assert!(!iface.contains(Ipv4Addr::new(192, 168, 11, 5)));
        assert!(!iface.is_loopback());
    }

    /// The real enumeration on the machine running the tests: loopback is always there, and
    /// every address it reports can be bound (which discovery relies on).
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn enumerates_this_machine() {
        let found = interfaces().expect("enumeration failed");
        assert!(
            found
                .iter()
                .any(|i| i.addr == Ipv4Addr::LOCALHOST && i.is_loopback()),
            "no 127.0.0.1 in {found:?}"
        );
        for iface in &found {
            std::net::UdpSocket::bind((iface.addr, 0))
                .unwrap_or_else(|e| panic!("can't bind {iface:?}: {e}"));
        }
    }
}
