//! Windows: local addresses and netmasks from the IPv4 route table that `route.exe print -4`
//! prints.

use std::net::Ipv4Addr;

#[cfg(windows)]
use aravis_port_core::Result;

use super::{mask_len, NetworkInterface};

#[cfg(windows)]
pub(super) fn interfaces() -> Result<Vec<NetworkInterface>> {
    use std::os::windows::process::CommandExt;

    /// `CREATE_NO_WINDOW`: no console window flashes up when a GUI application enumerates.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    // The full path, never a bare `route`: Windows searches the current directory first.
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    let route = std::path::Path::new(&root)
        .join("System32")
        .join("route.exe");
    let mut cmd = std::process::Command::new(route);
    cmd.args(["print", "-4"]).creation_flags(CREATE_NO_WINDOW);
    let text = super::run_tool(cmd)?;
    let found = parse_route_print(&text);
    if found.is_empty() {
        return Err(super::invalid_data("route.exe printed no IPv4 routes"));
    }
    Ok(found)
}

/// The interfaces in a `route print -4` listing.
///
/// An active route row has five columns: destination, netmask, gateway, interface, metric. Only
/// the IP and number columns are read: the first two and the last two fields. The gateway in
/// between is skipped because it's localized for on-link routes, and may be several words
/// (`On-link`, `Auf Verbindung`, `Sur le lien`). Rows of fewer than five fields, such as the
/// persistent routes, are left out, as is the interface list (no IP-shaped fields). Each distinct interface column is a local address;
/// its netmask is the one of its longest connected route (`destination == addr & mask`,
/// excluding the default route), or /32 if it has none.
pub(super) fn parse_route_print(text: &str) -> Vec<NetworkInterface> {
    let rows: Vec<(Ipv4Addr, Ipv4Addr, Ipv4Addr)> = text
        .lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let [dest, mask, .., iface, metric] = fields[..] else {
                return None;
            };
            if fields.len() < 5 {
                return None;
            }
            metric.parse::<u32>().ok()?;
            Some((dest.parse().ok()?, mask.parse().ok()?, iface.parse().ok()?))
        })
        .collect();

    let mut addrs: Vec<Ipv4Addr> = Vec::new();
    for &(_, _, iface) in &rows {
        if !iface.is_unspecified() && !addrs.contains(&iface) {
            addrs.push(iface);
        }
    }

    addrs
        .into_iter()
        .map(|addr| {
            let netmask = rows
                .iter()
                .filter(|&&(dest, mask, iface)| {
                    let len = mask_len(mask);
                    iface == addr
                        && (1..32).contains(&len)
                        && u32::from(addr) & u32::from(mask) == u32::from(dest)
                })
                .map(|&(_, mask, _)| mask)
                .max_by_key(|&mask| mask_len(mask))
                .unwrap_or(Ipv4Addr::BROADCAST);
            NetworkInterface::new(None, addr, netmask)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROUTE_PRINT_EN: &str = "\
===========================================================================
Interface List
 12...00 15 5d 01 02 03 ......Intel(R) Ethernet Connection I219-LM
  7...a0 36 9f 11 22 33 ......Intel(R) Ethernet Server Adapter I350-T2
  1...........................Software Loopback Interface 1
===========================================================================

IPv4 Route Table
===========================================================================
Active Routes:
Network Destination        Netmask          Gateway       Interface  Metric
          0.0.0.0          0.0.0.0      192.168.1.1    192.168.1.100     25
         10.0.0.0        255.0.0.0      192.168.1.5    192.168.1.100     26
        127.0.0.0        255.0.0.0         On-link         127.0.0.1    331
        127.0.0.1  255.255.255.255         On-link         127.0.0.1    331
  127.255.255.255  255.255.255.255         On-link         127.0.0.1    331
      169.254.0.0      255.255.0.0         On-link       169.254.1.1    281
      169.254.1.1  255.255.255.255         On-link       169.254.1.1    281
  169.254.255.255  255.255.255.255         On-link       169.254.1.1    281
      192.168.1.0    255.255.255.0         On-link     192.168.1.100    281
    192.168.1.100  255.255.255.255         On-link     192.168.1.100    281
    192.168.1.255  255.255.255.255         On-link     192.168.1.100    281
        224.0.0.0        240.0.0.0         On-link         127.0.0.1    331
        224.0.0.0        240.0.0.0         On-link       169.254.1.1    281
        224.0.0.0        240.0.0.0         On-link     192.168.1.100    281
  255.255.255.255  255.255.255.255         On-link         127.0.0.1    331
  255.255.255.255  255.255.255.255         On-link       169.254.1.1    281
  255.255.255.255  255.255.255.255         On-link     192.168.1.100    281
===========================================================================
Persistent Routes:
  Network Address          Netmask  Gateway Address  Metric
         10.0.0.0        255.0.0.0      192.168.1.5       1
===========================================================================
";

    const ROUTE_PRINT_DE: &str = "\
===========================================================================
Schnittstellenliste
  7...a0 36 9f 11 22 33 ......Intel(R) Ethernet Server Adapter I350-T2
  1...........................Software Loopback Interface 1
===========================================================================

IPv4-Routentabelle
===========================================================================
Aktive Routen:
     Netzwerkziel    Netzwerkmaske          Gateway    Schnittstelle Metrik
        127.0.0.0        255.0.0.0   Auf Verbindung         127.0.0.1    331
        127.0.0.1  255.255.255.255   Auf Verbindung         127.0.0.1    331
     192.168.50.0    255.255.255.0   Auf Verbindung      192.168.50.7    281
     192.168.50.7  255.255.255.255   Auf Verbindung      192.168.50.7    281
   192.168.50.255  255.255.255.255   Auf Verbindung      192.168.50.7    281
===========================================================================
Ständige Routen:
  Keine
";

    fn by_addr(found: &[NetworkInterface], addr: [u8; 4]) -> &NetworkInterface {
        found
            .iter()
            .find(|i| i.addr == Ipv4Addr::from(addr))
            .unwrap_or_else(|| panic!("{addr:?} missing from {found:?}"))
    }

    #[test]
    fn english_route_table() {
        let found = parse_route_print(ROUTE_PRINT_EN);
        assert_eq!(found.len(), 3, "{found:?}");

        let lan = by_addr(&found, [192, 168, 1, 100]);
        assert_eq!(lan.netmask, Ipv4Addr::new(255, 255, 255, 0));
        assert_eq!(lan.broadcast, Some(Ipv4Addr::new(192, 168, 1, 255)));
        assert_eq!(lan.name, None);

        let camera_nic = by_addr(&found, [169, 254, 1, 1]);
        assert_eq!(camera_nic.netmask, Ipv4Addr::new(255, 255, 0, 0));

        let lo = by_addr(&found, [127, 0, 0, 1]);
        assert!(lo.is_loopback());
        assert_eq!(lo.netmask, Ipv4Addr::new(255, 0, 0, 0));
    }

    /// The gateway column of on-link routes is two words in German (`Auf Verbindung`), so those
    /// rows have six fields, and here every route is on-link.
    #[test]
    fn german_route_table() {
        let found = parse_route_print(ROUTE_PRINT_DE);
        assert_eq!(found.len(), 2, "{found:?}");
        let nic = by_addr(&found, [192, 168, 50, 7]);
        assert_eq!(nic.netmask, Ipv4Addr::new(255, 255, 255, 0));
        assert!(found.iter().any(|i| i.is_loopback()));
    }

    #[test]
    fn garbage_is_an_error_not_a_panic() {
        for text in [
            "",
            "garbage",
            "\0\u{1}",
            "1.2.3.4 5.6.7.8 x 9.9.9.9 notanumber",
        ] {
            assert_eq!(parse_route_print(text), [], "{text:?}");
        }
    }

    #[test]
    fn truncated_output_is_an_error_not_a_panic() {
        for end in 0..ROUTE_PRINT_EN.len() {
            let _ = parse_route_print(&ROUTE_PRINT_EN[..end]);
        }
    }
}
