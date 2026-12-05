//! macOS and the BSDs: local addresses from the output of `/sbin/ifconfig`.

use std::net::Ipv4Addr;

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
use aravis_port_core::Result;

use super::NetworkInterface;

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
pub(super) fn interfaces() -> Result<Vec<NetworkInterface>> {
    let text = super::run_tool(std::process::Command::new("/sbin/ifconfig"))?;
    let found = parse_ifconfig(&text);
    if found.is_empty() {
        return Err(super::invalid_data("ifconfig listed no IPv4 addresses"));
    }
    Ok(found)
}

/// The IPv4 addresses of the interfaces that are up in an `ifconfig` listing.
///
/// An unindented `name: flags=8863<UP,BROADCAST,...> mtu 1500` line starts an interface; its
/// indented `inet A [--> P] netmask 0xffffff00 [broadcast B]` lines are its addresses. The
/// netmask may also be dotted. Interfaces without `UP` and lines that don't parse are skipped.
pub(super) fn parse_ifconfig(text: &str) -> Vec<NetworkInterface> {
    let mut current: Option<(String, bool)> = None;
    let mut found = Vec::new();

    for line in text.lines() {
        if !line.starts_with(char::is_whitespace) {
            current = line.split_once(": flags=").map(|(name, rest)| {
                let flags = rest
                    .split_once('<')
                    .and_then(|(_, f)| f.split_once('>'))
                    .map_or("", |(f, _)| f);
                (name.to_string(), flags.split(',').any(|f| f == "UP"))
            });
            continue;
        }
        let Some((name, true)) = &current else {
            continue;
        };
        let mut fields = line.split_whitespace();
        if fields.next() != Some("inet") {
            continue;
        }
        let Some(addr) = fields.next().and_then(|a| a.parse::<Ipv4Addr>().ok()) else {
            continue;
        };
        let (mut netmask, mut broadcast) = (None, None);
        while let Some(key) = fields.next() {
            match key {
                "netmask" => netmask = fields.next().and_then(parse_netmask),
                "broadcast" => broadcast = fields.next().and_then(|b| b.parse().ok()),
                _ => {}
            }
        }
        let Some(netmask) = netmask else {
            continue;
        };
        let mut iface = NetworkInterface::new(Some(name.clone()), addr, netmask);
        if broadcast.is_some() {
            iface.broadcast = broadcast;
        }
        found.push(iface);
    }
    found
}

/// `0xffffff00` (macOS, FreeBSD) or `255.255.255.0`.
fn parse_netmask(text: &str) -> Option<Ipv4Addr> {
    match text.strip_prefix("0x") {
        Some(hex) => u32::from_str_radix(hex, 16).ok().map(Ipv4Addr::from),
        None => text.parse().ok(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const IFCONFIG: &str = "\
lo0: flags=8049<UP,LOOPBACK,RUNNING,MULTICAST> mtu 16384
\toptions=1203<RXCSUM,TXCSUM,TXSTATUS,SW_TIMESTAMP>
\tinet 127.0.0.1 netmask 0xff000000
\tinet6 ::1 prefixlen 128
\tinet6 fe80::1%lo0 prefixlen 64 scopeid 0x1
en0: flags=8863<UP,BROADCAST,SMART,RUNNING,SIMPLEX,MULTICAST> mtu 1500
\tether a4:83:e7:00:00:01
\tinet 192.168.1.23 netmask 0xffffff00 broadcast 192.168.1.255
\tstatus: active
en5: flags=8822<BROADCAST,SMART,SIMPLEX,MULTICAST> mtu 1500
\tinet 10.1.1.1 netmask 0xffffff00 broadcast 10.1.1.255
\tstatus: inactive
en7: flags=8863<UP,BROADCAST,SMART,RUNNING,SIMPLEX,MULTICAST> mtu 9000
\tinet 169.254.1.1 netmask 255.255.0.0 broadcast 169.254.255.255
utun3: flags=8051<UP,POINTOPOINT,RUNNING,MULTICAST> mtu 1380
\tinet 10.8.0.2 --> 10.8.0.2 netmask 0xffffffff
";

    #[test]
    fn up_interfaces_and_their_addresses() {
        let found = parse_ifconfig(IFCONFIG);
        let names: Vec<_> = found.iter().map(|i| i.name.as_deref().unwrap()).collect();
        assert_eq!(names, ["lo0", "en0", "en7", "utun3"]);

        assert!(found[0].is_loopback());
        assert_eq!(found[0].netmask, Ipv4Addr::new(255, 0, 0, 0));

        assert_eq!(found[1].addr, Ipv4Addr::new(192, 168, 1, 23));
        assert_eq!(found[1].netmask, Ipv4Addr::new(255, 255, 255, 0));
        assert_eq!(found[1].broadcast, Some(Ipv4Addr::new(192, 168, 1, 255)));

        assert_eq!(found[2].netmask, Ipv4Addr::new(255, 255, 0, 0));

        assert_eq!(found[3].addr, Ipv4Addr::new(10, 8, 0, 2));
        assert_eq!(found[3].broadcast, None);
    }

    #[test]
    fn garbage_is_an_error_not_a_panic() {
        let texts = [
            "",
            "garbage",
            "x: flags=<UP\n\tinet",
            "x: flags=1<UP>\n\tinet 1.2.3.4 netmask\n\tinet 1.2.3.4 netmask 0xzz\n",
            "\tinet 1.2.3.4 netmask 0xffffff00",
        ];
        for text in texts {
            assert_eq!(parse_ifconfig(text), [], "{text:?}");
        }
    }

    #[test]
    fn truncated_output_is_an_error_not_a_panic() {
        for end in 0..IFCONFIG.len() {
            let _ = parse_ifconfig(&IFCONFIG[..end]);
        }
    }
}
