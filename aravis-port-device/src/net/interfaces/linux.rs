//! Linux/Android: local addresses from `/proc/net/fib_trie`, names and netmasks from
//! `/proc/net/route`.

use std::net::Ipv4Addr;

use aravis_port_core::Result;

use super::{invalid_data, prefix_to_mask, NetworkInterface};

/// `RTF_UP` and `RTF_GATEWAY` from `<linux/route.h>`.
const RTF_UP: u32 = 0x1;
const RTF_GATEWAY: u32 = 0x2;

#[cfg(any(target_os = "linux", target_os = "android"))]
pub(super) fn interfaces() -> Result<Vec<NetworkInterface>> {
    let fib_trie = std::fs::read_to_string("/proc/net/fib_trie")?;
    let route = std::fs::read_to_string("/proc/net/route")?;
    Ok(join(
        &parse_fib_trie_local(&fib_trie)?,
        &parse_proc_net_route(&route)?,
    ))
}

/// One row of `/proc/net/route` (the main routing table).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Route {
    pub iface: String,
    pub destination: Ipv4Addr,
    pub gateway: Ipv4Addr,
    pub flags: u32,
    pub metric: u32,
    pub mask: Ipv4Addr,
}

/// The local addresses in the `Local:` table of `/proc/net/fib_trie`: each leaf
/// (`|-- A.B.C.D`) with a `/32 host LOCAL` entry under it. Other tables (`Main:`, `Id N:` with
/// policy routing) are skipped; their order varies by kernel version. The `127.0.0.0 /8 host
/// LOCAL` entry and the `BROADCAST` leaves are not addresses and are skipped too.
///
/// An error when there's no `Local:` table at all, which means this isn't a `fib_trie` listing.
pub(super) fn parse_fib_trie_local(text: &str) -> Result<Vec<Ipv4Addr>> {
    let mut saw_local = false;
    let mut in_local = false;
    let mut leaf: Option<Ipv4Addr> = None;
    let mut addrs = Vec::new();

    for line in text.lines() {
        let trimmed = line.trim();
        if !line.starts_with(char::is_whitespace) && trimmed.ends_with(':') {
            in_local = trimmed == "Local:";
            saw_local |= in_local;
            leaf = None;
            continue;
        }
        if !in_local {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("|--") {
            leaf = rest.trim().parse().ok();
        } else if trimmed.starts_with("+--") {
            leaf = None;
        } else if let Some(entry) = trimmed.strip_prefix('/') {
            let mut fields = entry.split_whitespace();
            let is_host_local = fields.next() == Some("32")
                && fields.next() == Some("host")
                && fields.next() == Some("LOCAL");
            if let (true, Some(addr)) = (is_host_local, leaf) {
                if !addrs.contains(&addr) {
                    addrs.push(addr);
                }
            }
        }
    }

    if !saw_local {
        return Err(invalid_data("/proc/net/fib_trie has no Local: table"));
    }
    Ok(addrs)
}

/// The rows of `/proc/net/route`. Columns are found by their header names; rows that don't
/// parse are skipped. An error when the header is missing.
pub(super) fn parse_proc_net_route(text: &str) -> Result<Vec<Route>> {
    let mut lines = text.lines();
    let header: Vec<&str> = lines
        .next()
        .ok_or_else(|| invalid_data("/proc/net/route is empty"))?
        .split_whitespace()
        .collect();
    let column = |name: &str| {
        header
            .iter()
            .position(|h| *h == name)
            .ok_or_else(|| invalid_data(format!("/proc/net/route has no {name} column")))
    };
    let (iface, dest, gw, flags, metric, mask) = (
        column("Iface")?,
        column("Destination")?,
        column("Gateway")?,
        column("Flags")?,
        column("Metric")?,
        column("Mask")?,
    );

    let routes = lines
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            Some(Route {
                iface: (*fields.get(iface)?).to_string(),
                destination: parse_hex_addr(fields.get(dest)?)?,
                gateway: parse_hex_addr(fields.get(gw)?)?,
                flags: u32::from_str_radix(fields.get(flags)?, 16).ok()?,
                metric: fields.get(metric)?.parse().ok()?,
                mask: parse_hex_addr(fields.get(mask)?)?,
            })
        })
        .collect();
    Ok(routes)
}

/// An address column of `/proc/net/route`. The kernel prints the raw network-order `__be32`
/// with `%08X`, so the text is the in-memory bytes read as a native-endian integer: byte
/// reversed on little-endian hosts (`0100A8C0` is 192.168.0.1), in order on big-endian ones.
/// `to_ne_bytes` undoes exactly that on either.
fn parse_hex_addr(hex: &str) -> Option<Ipv4Addr> {
    if hex.len() != 8 {
        return None;
    }
    u32::from_str_radix(hex, 16)
        .ok()
        .map(|raw| Ipv4Addr::from(raw.to_ne_bytes()))
}

/// Pair each local address with its connected route: up, no gateway, not a default route, and
/// `addr & mask == destination`. The longest mask wins, then the lowest metric. An address with
/// no such route (loopback, `noprefixroute`) is a nameless /32.
pub(super) fn join(addrs: &[Ipv4Addr], routes: &[Route]) -> Vec<NetworkInterface> {
    addrs
        .iter()
        .map(|&addr| {
            let connected = routes
                .iter()
                .filter(|r| {
                    let mask = u32::from(r.mask);
                    r.flags & RTF_UP != 0
                        && r.flags & RTF_GATEWAY == 0
                        && r.gateway.is_unspecified()
                        && mask != 0
                        && u32::from(addr) & mask == u32::from(r.destination)
                })
                .min_by_key(|r| (std::cmp::Reverse(u32::from(r.mask)), r.metric));
            match connected {
                Some(r) => NetworkInterface::new(Some(r.iface.clone()), addr, r.mask),
                None if addr.is_loopback() => NetworkInterface::new(None, addr, prefix_to_mask(8)),
                None => NetworkInterface::new(None, addr, prefix_to_mask(32)),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Modeled on a real workstation: Main before Local (kernels since 4.x), a VPN (`tun0`), a
    /// WireGuard tunnel, docker bridges, a link-local camera NIC, and loopback.
    const FIB_TRIE: &str = "\
Main:
  +-- 0.0.0.0/0 3 0 5
     +-- 0.0.0.0/4 2 0 2
        |-- 0.0.0.0
           /0 universe UNICAST
        +-- 10.0.0.0/12 2 0 2
           |-- 10.0.23.0
              /24 link UNICAST
           |-- 10.10.0.0
              /24 link UNICAST
     +-- 168.0.0.0/5 2 0 2
        |-- 169.254.0.0
           /16 link UNICAST
        |-- 172.17.0.0
           /16 link UNICAST
     +-- 192.168.0.0/16 2 0 1
        |-- 192.168.10.0
           /24 link UNICAST
Local:
  +-- 0.0.0.0/0 3 0 4
     +-- 10.0.0.0/12 2 0 2
        +-- 10.0.23.0/24 2 0 2
           |-- 10.0.23.31
              /32 host LOCAL
           |-- 10.0.23.255
              /32 link BROADCAST
        +-- 10.10.0.0/24 2 0 2
           |-- 10.10.0.3
              /32 host LOCAL
           |-- 10.10.0.255
              /32 link BROADCAST
     +-- 127.0.0.0/8 2 0 2
        +-- 127.0.0.0/31 1 0 0
           |-- 127.0.0.0
              /8 host LOCAL
           |-- 127.0.0.1
              /32 host LOCAL
        |-- 127.255.255.255
           /32 link BROADCAST
     +-- 168.0.0.0/5 2 0 2
        +-- 169.254.0.0/16 2 0 2
           |-- 169.254.1.1
              /32 host LOCAL
           |-- 169.254.255.255
              /32 link BROADCAST
        +-- 172.17.0.0/16 2 0 2
           |-- 172.17.0.1
              /32 host LOCAL
           |-- 172.17.255.255
              /32 link BROADCAST
     +-- 192.168.10.0/24 2 0 2
        |-- 192.168.10.42
           /32 host LOCAL
        |-- 192.168.10.255
           /32 link BROADCAST
";

    const ROUTE: &str = "\
Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT
enp0s31f6\t00000000\t010AA8C0\t0003\t0\t0\t0\t00000000\t0\t0\t0
enp0s31f6\t00000000\t010AA8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0
tun0\t0017000A\t00000000\t0001\t0\t0\t0\t00FFFFFF\t0\t0\t0
wg0\t00000A0A\t00000000\t0001\t0\t0\t0\t00FFFFFF\t0\t0\t0
enp9s0f0\t0000FEA9\t00000000\t0001\t0\t0\t101\t0000FFFF\t0\t0\t0
docker0\t000011AC\t00000000\t0001\t0\t0\t0\t0000FFFF\t0\t0\t0
enp0s31f6\t000AA8C0\t00000000\t0001\t0\t0\t100\t00FFFFFF\t0\t0\t0
tun0\t0073A8C0\t0117000A\t0003\t0\t0\t0\t00FFFFFF\t0\t0\t0
";

    fn by_addr(found: &[NetworkInterface], addr: [u8; 4]) -> &NetworkInterface {
        found
            .iter()
            .find(|i| i.addr == Ipv4Addr::from(addr))
            .unwrap_or_else(|| panic!("{addr:?} missing from {found:?}"))
    }

    #[test]
    fn local_addresses_come_from_the_local_table_only() {
        let addrs = parse_fib_trie_local(FIB_TRIE).unwrap();
        assert_eq!(
            addrs,
            [
                Ipv4Addr::new(10, 0, 23, 31),
                Ipv4Addr::new(10, 10, 0, 3),
                Ipv4Addr::new(127, 0, 0, 1),
                Ipv4Addr::new(169, 254, 1, 1),
                Ipv4Addr::new(172, 17, 0, 1),
                Ipv4Addr::new(192, 168, 10, 42),
            ]
        );
    }

    /// Older kernels list Local before Main, and policy routing adds `Id N:` tables.
    #[test]
    fn section_order_and_extra_tables_dont_matter() {
        let text = "\
Local:
  +-- 0.0.0.0/0 3 0 4
     |-- 192.168.10.42
        /32 host LOCAL
Id 100:
  +-- 0.0.0.0/0 3 0 4
     |-- 10.9.9.9
        /32 host LOCAL
Main:
  +-- 0.0.0.0/0 3 0 5
     |-- 10.8.8.8
        /32 host LOCAL
";
        assert_eq!(
            parse_fib_trie_local(text).unwrap(),
            [Ipv4Addr::new(192, 168, 10, 42)]
        );
    }

    #[test]
    fn route_addresses_decode_from_native_endian_hex() {
        let routes = parse_proc_net_route(ROUTE).unwrap();
        assert_eq!(routes.len(), 8);
        let camera_nic = &routes[4];
        assert_eq!(camera_nic.iface, "enp9s0f0");
        assert_eq!(camera_nic.metric, 101);
        if cfg!(target_endian = "little") {
            assert_eq!(camera_nic.destination, Ipv4Addr::new(169, 254, 0, 0));
            assert_eq!(camera_nic.mask, Ipv4Addr::new(255, 255, 0, 0));
            assert_eq!(routes[0].gateway, Ipv4Addr::new(192, 168, 10, 1));
        }
    }

    #[cfg(target_endian = "little")]
    #[test]
    fn addresses_join_their_connected_route() {
        let found = join(
            &parse_fib_trie_local(FIB_TRIE).unwrap(),
            &parse_proc_net_route(ROUTE).unwrap(),
        );
        assert_eq!(found.len(), 6);

        let camera_nic = by_addr(&found, [169, 254, 1, 1]);
        assert_eq!(camera_nic.name.as_deref(), Some("enp9s0f0"));
        assert_eq!(camera_nic.netmask, Ipv4Addr::new(255, 255, 0, 0));
        assert_eq!(
            camera_nic.broadcast,
            Some(Ipv4Addr::new(169, 254, 255, 255))
        );

        // Picks the connected /24, not the default route through a gateway on the same NIC.
        let lan = by_addr(&found, [192, 168, 10, 42]);
        assert_eq!(lan.name.as_deref(), Some("enp0s31f6"));
        assert_eq!(lan.broadcast, Some(Ipv4Addr::new(192, 168, 10, 255)));

        assert_eq!(
            by_addr(&found, [10, 0, 23, 31]).name.as_deref(),
            Some("tun0")
        );

        let lo = by_addr(&found, [127, 0, 0, 1]);
        assert!(lo.is_loopback());
        assert_eq!(lo.name, None);
        assert_eq!(lo.netmask, Ipv4Addr::new(255, 0, 0, 0));
    }

    #[test]
    fn address_without_connected_route_is_a_nameless_host() {
        let found = join(&[Ipv4Addr::new(10, 1, 2, 3)], &[]);
        assert_eq!(found[0].name, None);
        assert_eq!(found[0].netmask, Ipv4Addr::BROADCAST);
        assert_eq!(found[0].broadcast, None);
    }

    /// A route with the longer mask wins over a broader one covering the same address.
    #[test]
    fn longest_connected_route_wins() {
        let route = |iface: &str, dest: [u8; 4], mask: [u8; 4]| Route {
            iface: iface.to_string(),
            destination: Ipv4Addr::from(dest),
            gateway: Ipv4Addr::UNSPECIFIED,
            flags: RTF_UP,
            metric: 0,
            mask: Ipv4Addr::from(mask),
        };
        let routes = [
            route("wide", [10, 0, 0, 0], [255, 0, 0, 0]),
            route("narrow", [10, 1, 2, 0], [255, 255, 255, 0]),
        ];
        let found = join(&[Ipv4Addr::new(10, 1, 2, 3)], &routes);
        assert_eq!(found[0].name.as_deref(), Some("narrow"));
    }

    #[test]
    fn garbage_fib_trie_is_an_error_not_a_panic() {
        for text in [
            "",
            "garbage",
            "\0\u{1}\u{2}",
            "Main:\n  |-- 1.2.3.4\n /32 host LOCAL",
        ] {
            assert!(parse_fib_trie_local(text).is_err(), "{text:?}");
        }
    }

    #[test]
    fn truncated_fib_trie_keeps_what_it_has() {
        for end in 0..FIB_TRIE.len() {
            if FIB_TRIE.is_char_boundary(end) {
                let _ = parse_fib_trie_local(&FIB_TRIE[..end]);
            }
        }
        let cut = FIB_TRIE.find("169.254.255.255").unwrap();
        let addrs = parse_fib_trie_local(&FIB_TRIE[..cut]).unwrap();
        assert!(addrs.contains(&Ipv4Addr::new(169, 254, 1, 1)));
    }

    #[test]
    fn garbage_route_table_is_an_error_not_a_panic() {
        for text in ["", "garbage", "Iface Destination Gateway Flags Metric"] {
            assert!(parse_proc_net_route(text).is_err(), "{text:?}");
        }
        let header = ROUTE.lines().next().unwrap();
        let rows = format!(
            "{header}\neth0 XYZ 00000000 0001 0 0 0 00FFFFFF\neth0 0000\nonlyname\n\
             eth0 0000000A 00000000 zz 0 0 0 000000FF 0 0 0\n"
        );
        assert_eq!(parse_proc_net_route(&rows).unwrap(), []);
    }

    #[test]
    fn truncated_route_table_is_an_error_not_a_panic() {
        for end in 0..ROUTE.len() {
            let _ = parse_proc_net_route(&ROUTE[..end]);
        }
    }
}
