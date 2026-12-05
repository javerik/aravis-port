use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::time::{Duration, Instant};

use aravis_port_core::gvcp::{
    self, Command, DiscoveryAck, ForceIpCmd, GvcpHeader, GvcpPayload, PacketFlags, PacketType,
    HEADER_LEN,
};
use aravis_port_core::{Error, MacAddress, Result};

/// Options for a discovery round: the local addresses to broadcast from, each with an optional
/// directed broadcast address. [`DiscoveryOptions::all_interfaces`] fills them from the local
/// network interfaces, as Aravis does. The default is `0.0.0.0` alone, which reaches only the
/// network of the OS default route.
#[derive(Debug, Clone)]
pub struct DiscoveryOptions {
    pub bind_addrs: Vec<(Ipv4Addr, Option<Ipv4Addr>)>,
    /// How long to listen for acks, applied **per bind address**: each one gets its own full
    /// window. They listen concurrently, so a round takes about `timeout` however many there are.
    pub timeout: Duration,
}

impl Default for DiscoveryOptions {
    fn default() -> Self {
        Self {
            bind_addrs: vec![(Ipv4Addr::UNSPECIFIED, None)],
            timeout: Duration::from_millis(1000),
        }
    }
}

impl DiscoveryOptions {
    /// Discover through every local interface ([`super::interfaces`]), loopback included, each
    /// with its directed broadcast address. If the interfaces can't be listed, or there are none,
    /// this falls back to `0.0.0.0` (the default-route network) and logs a warning.
    pub fn all_interfaces(timeout: Duration) -> Self {
        let bind_addrs = match super::interfaces() {
            Ok(found) if !found.is_empty() => found
                .into_iter()
                .map(|iface| (iface.addr, iface.broadcast))
                .collect(),
            Ok(_) => {
                log::warn!("no local IPv4 interfaces found; discovering through 0.0.0.0");
                vec![(Ipv4Addr::UNSPECIFIED, None)]
            }
            Err(e) => {
                log::warn!("can't list local interfaces ({e}); discovering through 0.0.0.0");
                vec![(Ipv4Addr::UNSPECIFIED, None)]
            }
        };
        Self {
            bind_addrs,
            timeout,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredDevice {
    pub manufacturer: String,
    pub model: String,
    pub serial: String,
    pub version: String,
    pub mac: MacAddress,
    pub current_ip: Ipv4Addr,
    pub current_subnet_mask: Ipv4Addr,
    pub current_gateway: Ipv4Addr,
    /// The local address the device was discovered through (`0.0.0.0` for an unbound round).
    /// [`force_ip`] sends from it.
    pub interface_addr: Ipv4Addr,
    /// `"vendor-model-serial"`, falling back to the MAC string if serial is empty.
    pub id: String,
}

fn sanitize_id_component(s: &str) -> String {
    s.trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect()
}

impl DiscoveredDevice {
    /// Whether the device's address is in the same subnet, under the device's own mask, as the
    /// local address it was discovered through. A device outside it can only answer by
    /// broadcast and can't be connected to; give it an address in the interface's subnet with
    /// [`force_ip`] first. `true` when the round wasn't bound to an interface (nothing to
    /// compare with).
    pub fn is_in_interface_subnet(&self) -> bool {
        if self.interface_addr.is_unspecified() {
            return true;
        }
        let mask = u32::from(self.current_subnet_mask);
        u32::from(self.current_ip) & mask == u32::from(self.interface_addr) & mask
    }

    fn from_ack(ack: &DiscoveryAck, interface_addr: Ipv4Addr) -> Self {
        let manufacturer = ack.manufacturer();
        let model = ack.model();
        let mac = ack.mac();
        let mut serial = ack.serial();
        if serial.trim().is_empty() {
            serial = mac.to_string();
        }
        let id = format!(
            "{}-{}-{}",
            sanitize_id_component(&manufacturer),
            sanitize_id_component(&model),
            sanitize_id_component(&serial)
        );
        Self {
            manufacturer,
            model,
            serial,
            version: ack.version(),
            mac,
            current_ip: ack.current_ip(),
            current_subnet_mask: ack.current_subnet_mask(),
            current_gateway: ack.current_gateway(),
            interface_addr,
            id,
        }
    }
}

/// Broadcast a `DISCOVERY_CMD` from every configured bind address and collect `DISCOVERY_ACK`
/// responses, deduplicated by MAC address (the first bind address to hear a device wins).
///
/// Each bind address gets its own socket and its own full `opts.timeout` listening window, and
/// they all run concurrently. An address that fails (it can't be bound, or its interface has no
/// carrier) is logged and skipped so the others still report their cameras; the round fails only
/// if every address does, with the first error.
///
/// The command allows a broadcast ack, so a device whose IP isn't in the interface's subnet
/// still answers (by broadcast, since it can't reach the requester by unicast). Such a device
/// is reported with [`DiscoveredDevice::is_in_interface_subnet`] `false`; fix its address with
/// [`force_ip`].
pub fn discover(opts: &DiscoveryOptions) -> Result<Vec<DiscoveredDevice>> {
    let rounds: Vec<Result<Vec<DiscoveredDevice>>> = std::thread::scope(|scope| {
        let handles: Vec<_> = opts
            .bind_addrs
            .iter()
            .map(|&(bind_addr, directed_broadcast)| {
                let targets = broadcast_targets(directed_broadcast, gvcp::PORT);
                scope.spawn(move || discover_from(bind_addr, &targets, opts.timeout))
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| {
                handle.join().unwrap_or_else(|_| {
                    Err(Error::Io(std::io::Error::other(
                        "discovery thread panicked",
                    )))
                })
            })
            .collect()
    });

    let mut found: Vec<DiscoveredDevice> = Vec::new();
    let mut first_error = None;
    let mut any_ok = false;
    for ((bind_addr, _), round) in opts.bind_addrs.iter().zip(rounds) {
        match round {
            Ok(devices) => {
                any_ok = true;
                for device in devices {
                    if !found.iter().any(|d| d.mac == device.mac) {
                        found.push(device);
                    }
                }
            }
            Err(e) => {
                log::warn!("discovery through {bind_addr} failed: {e}");
                first_error.get_or_insert(e);
            }
        }
    }

    match first_error {
        Some(e) if !any_ok => Err(e),
        _ => Ok(found),
    }
}

/// `255.255.255.255` and, if given, a directed broadcast address, on `port`.
fn broadcast_targets(directed_broadcast: Option<Ipv4Addr>, port: u16) -> Vec<SocketAddrV4> {
    let mut targets = vec![SocketAddrV4::new(Ipv4Addr::BROADCAST, port)];
    targets.extend(directed_broadcast.map(|dir| SocketAddrV4::new(dir, port)));
    targets
}

/// A socket bound to `bind_addr`, with broadcast enabled, plus a listener for broadcast answers
/// to it.
///
/// A device outside the interface's subnet answers with a broadcast to `255.255.255.255` and
/// the requester's port. Linux (and the BSDs) deliver a broadcast only to sockets bound to the
/// wildcard or the broadcast address, never to one bound to an interface address, and the
/// wildcard on the same port would clash with the bound socket without `SO_REUSEADDR`, which
/// `std` can't set. Binding `255.255.255.255` on the same port doesn't clash. Where that bind
/// is refused (Windows, which delivers broadcasts to interface-bound sockets anyway; macOS),
/// there's no listener. A wildcard `bind_addr` receives broadcasts itself and needs none.
struct RequestSockets {
    socket: UdpSocket,
    listener: Option<UdpSocket>,
}

impl RequestSockets {
    /// How long one `recv` waits before the other socket gets its turn.
    const POLL: Duration = Duration::from_millis(20);

    fn bind(bind_addr: Ipv4Addr) -> Result<Self> {
        let socket = UdpSocket::bind((bind_addr, 0))?;
        socket.set_broadcast(true)?;
        socket.set_read_timeout(Some(Self::POLL))?;
        let listener = if bind_addr.is_unspecified() {
            None
        } else {
            let port = socket.local_addr()?.port();
            match UdpSocket::bind((Ipv4Addr::BROADCAST, port)) {
                Ok(listener) => {
                    listener.set_read_timeout(Some(Self::POLL))?;
                    Some(listener)
                }
                Err(e) => {
                    log::debug!("no broadcast-ack listener for {bind_addr}:{port}: {e}");
                    None
                }
            }
        };
        Ok(Self { socket, listener })
    }

    /// Send `packet` to every target. Only the first send must succeed; the others (directed
    /// broadcasts) are best effort.
    fn send(&self, packet: &[u8], targets: &[SocketAddrV4]) -> Result<()> {
        for (i, target) in targets.iter().enumerate() {
            match self.socket.send_to(packet, target) {
                Ok(_) => {}
                Err(e) if i == 0 => return Err(Error::Io(e)),
                Err(e) => log::debug!("send to {target} failed: {e}"),
            }
        }
        Ok(())
    }

    /// The next datagram on either socket, or `None` after one poll interval each.
    fn recv(&self, buf: &mut [u8]) -> Result<Option<(usize, SocketAddr)>> {
        for socket in std::iter::once(&self.socket).chain(&self.listener) {
            match socket.recv_from(buf) {
                Ok(received) => return Ok(Some(received)),
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut => {}
                Err(e) => return Err(Error::Io(e)),
            }
        }
        Ok(None)
    }
}

/// The header of a `DISCOVERY_CMD`: ack required, broadcast ack allowed.
fn discovery_packet() -> [u8; HEADER_LEN] {
    GvcpHeader {
        packet_type: PacketType::Cmd,
        raw_flags: (PacketFlags::ACK_REQUIRED | PacketFlags::ALLOW_BROADCAST_ACK).bits(),
        command: Command::DiscoveryCmd,
        size: 0,
        id: 0xffff,
    }
    .to_bytes()
}

/// One bind address's part of a round: send to `targets` from it, then collect acks for
/// `timeout`.
fn discover_from(
    bind_addr: Ipv4Addr,
    targets: &[SocketAddrV4],
    timeout: Duration,
) -> Result<Vec<DiscoveredDevice>> {
    let sockets = RequestSockets::bind(bind_addr)?;
    // Bound to an interface address, the limited broadcast leaves through that interface.
    sockets.send(&discovery_packet(), targets)?;

    let mut found: HashMap<MacAddress, DiscoveredDevice> = HashMap::new();
    let deadline = Instant::now() + timeout;
    let mut buf = [0u8; 1024];
    while Instant::now() < deadline {
        let Some((n, _from)) = sockets.recv(&mut buf)? else {
            continue;
        };
        let Ok(header) = GvcpHeader::from_bytes(&buf[..n]) else {
            continue;
        };
        if header.packet_type != PacketType::Ack || header.command != Command::DiscoveryAck {
            continue;
        }
        if let Ok(ack) = DiscoveryAck::decode(&buf[HEADER_LEN..n]) {
            let device = DiscoveredDevice::from_ack(&ack, bind_addr);
            found.entry(device.mac).or_insert(device);
        }
    }

    Ok(found.into_values().collect())
}

/// Give the device `device` (found by [`discover`]) the address `ip` with `subnet_mask` and
/// `gateway`, through a `FORCEIP_CMD` broadcast from the interface it was found on. This works
/// for a device whose address isn't reachable by unicast, which is what it is for.
///
/// The new address is temporary: the device returns to its persistent or DHCP configuration
/// on its next restart. To keep it, connect afterwards and call
/// [`crate::Device::set_persistent_ip`].
///
/// The device is rediscovered by MAC until it reports `ip`, resending the command every second;
/// it is returned as found then. An error if it doesn't within `timeout` (a few seconds is
/// typical), or if `ip` is `0.0.0.0`.
pub fn force_ip(
    device: &DiscoveredDevice,
    ip: Ipv4Addr,
    subnet_mask: Ipv4Addr,
    gateway: Ipv4Addr,
    timeout: Duration,
) -> Result<DiscoveredDevice> {
    let targets = broadcast_targets(None, gvcp::PORT);
    force_ip_via(
        device.interface_addr,
        ForceIpCmd {
            mac: device.mac,
            ip,
            subnet_mask,
            gateway,
        },
        &targets,
        timeout,
    )
}

/// [`force_ip`] with explicit targets, for tests against a fake camera on another port.
fn force_ip_via(
    bind_addr: Ipv4Addr,
    cmd: ForceIpCmd,
    targets: &[SocketAddrV4],
    timeout: Duration,
) -> Result<DiscoveredDevice> {
    if cmd.ip.is_unspecified() {
        return Err(Error::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "force_ip needs a concrete address, not 0.0.0.0",
        )));
    }
    const RESEND: Duration = Duration::from_secs(1);
    /// One verifying discovery round.
    const VERIFY: Duration = Duration::from_millis(250);

    let payload = cmd.encode();
    let mut packet = GvcpHeader {
        packet_type: PacketType::Cmd,
        raw_flags: PacketFlags::ACK_REQUIRED.bits(),
        command: Command::ForceIpCmd,
        size: payload.len() as u16,
        id: 1,
    }
    .to_bytes()
    .to_vec();
    packet.extend_from_slice(&payload);

    let sockets = RequestSockets::bind(bind_addr)?;
    let deadline = Instant::now() + timeout;
    let mut next_send = Instant::now();
    loop {
        let now = Instant::now();
        if now >= next_send {
            sockets.send(&packet, targets)?;
            next_send = now + RESEND;
        }
        let window = VERIFY.min(deadline.saturating_duration_since(now));
        let verified = discover_from(bind_addr, targets, window)?
            .into_iter()
            .find(|d| d.mac == cmd.mac && d.current_ip == cmd.ip);
        if let Some(device) = verified {
            return Ok(device);
        }
        if Instant::now() >= deadline {
            return Err(Error::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!(
                    "device {} did not report {} within {timeout:?} after FORCEIP",
                    cmd.mac, cmd.ip
                ),
            )));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aravis_port_core::bootstrap::offset;

    fn ack_with(model: &str, serial: &str) -> DiscoveryAck {
        let mut raw = [0u8; offset::DISCOVERY_DATA_SIZE];
        let bytes = model.as_bytes();
        raw[offset::MODEL_NAME as usize..offset::MODEL_NAME as usize + bytes.len()]
            .copy_from_slice(bytes);
        let bytes = serial.as_bytes();
        raw[offset::SERIAL_NUMBER as usize..offset::SERIAL_NUMBER as usize + bytes.len()]
            .copy_from_slice(bytes);
        DiscoveryAck(raw)
    }

    #[test]
    fn id_falls_back_to_mac_when_serial_empty() {
        let ack = ack_with("C5-2040-GigE", "");
        let device = DiscoveredDevice::from_ack(&ack, Ipv4Addr::UNSPECIFIED);
        assert_eq!(device.serial, device.mac.to_string());
        assert!(device
            .id
            .ends_with(&sanitize_id_component(&device.mac.to_string())));
    }

    #[test]
    fn id_uses_manufacturer_model_serial() {
        let ack = ack_with("C5-2040-GigE", "21312821");
        let device = DiscoveredDevice::from_ack(&ack, Ipv4Addr::UNSPECIFIED);
        assert!(device.id.contains("C5-2040-GigE"));
        assert!(device.id.contains("21312821"));
    }

    /// Each bind address must get its own full listening window (a single shared deadline once
    /// let the first address consume the whole budget, silently returning only the first NIC's
    /// cameras), and they listen concurrently, so a round over many interfaces still takes about
    /// one window.
    #[test]
    fn every_bind_address_gets_a_full_window_concurrently() {
        let timeout = Duration::from_millis(300);
        let opts = DiscoveryOptions {
            bind_addrs: vec![(Ipv4Addr::LOCALHOST, None); 4],
            timeout,
        };

        let start = Instant::now();
        discover(&opts).unwrap();
        let elapsed = start.elapsed();

        assert!(elapsed >= timeout, "round ended early after {elapsed:?}");
        assert!(
            elapsed < timeout * 4,
            "four bind addresses took {elapsed:?}; they look sequential"
        );
    }

    /// 192.0.2.1 (TEST-NET-1) is no local address, so binding it fails.
    const UNBINDABLE: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);

    #[test]
    fn one_failing_address_does_not_abort_the_round() {
        let opts = DiscoveryOptions {
            bind_addrs: vec![(UNBINDABLE, None), (Ipv4Addr::LOCALHOST, None)],
            timeout: Duration::from_millis(100),
        };
        assert!(discover(&opts).is_ok());
    }

    #[test]
    fn every_address_failing_is_an_error() {
        let opts = DiscoveryOptions {
            bind_addrs: vec![(UNBINDABLE, None)],
            timeout: Duration::from_millis(100),
        };
        assert!(discover(&opts).is_err());
    }

    #[test]
    fn all_interfaces_lists_at_least_one_bind_address() {
        let opts = DiscoveryOptions::all_interfaces(Duration::from_millis(100));
        assert!(!opts.bind_addrs.is_empty());
        #[cfg(target_os = "linux")]
        assert!(opts
            .bind_addrs
            .iter()
            .any(|(a, _)| *a == Ipv4Addr::LOCALHOST));
    }

    /// A fake camera on 127.0.0.2/31, so the test's own 127.0.0.1 is outside its subnet, just as
    /// the C6 at 169.253.14.105/16 was for the NIC at 169.254.1.1.
    #[cfg(target_os = "linux")]
    fn camera_outside_the_subnet() -> aravis_port_fakecamera::FakeCamera {
        aravis_port_fakecamera::FakeCamera::start(aravis_port_fakecamera::FakeCameraConfig {
            gvcp_bind: SocketAddrV4::new(Ipv4Addr::new(127, 0, 0, 2), 0),
            discovery_netmask: Some(Ipv4Addr::new(255, 255, 255, 254)),
            ..Default::default()
        })
        .unwrap()
    }

    /// The camera can't reach the requester by unicast, so it broadcasts the ack, which only the
    /// listener bound to `255.255.255.255` receives on Linux.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_camera_outside_the_subnet_answers_by_broadcast() {
        let camera = camera_outside_the_subnet();
        let found = discover_from(
            Ipv4Addr::LOCALHOST,
            &[camera.local_addr()],
            Duration::from_millis(500),
        )
        .unwrap();
        assert_eq!(found.len(), 1, "{found:?}");
        let device = &found[0];
        assert_eq!(device.current_ip, Ipv4Addr::new(127, 0, 0, 2));
        assert_eq!(
            device.current_subnet_mask,
            Ipv4Addr::new(255, 255, 255, 254)
        );
        assert_eq!(device.interface_addr, Ipv4Addr::LOCALHOST);
        assert!(!device.is_in_interface_subnet());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn force_ip_moves_the_camera_into_the_subnet() {
        let camera = camera_outside_the_subnet();
        let mac = aravis_port_fakecamera::FakeCameraConfig::default().mac;
        let cmd = ForceIpCmd {
            mac,
            ip: Ipv4Addr::new(127, 0, 0, 9),
            subnet_mask: Ipv4Addr::new(255, 0, 0, 0),
            gateway: Ipv4Addr::new(127, 0, 0, 254),
        };
        let device = force_ip_via(
            Ipv4Addr::LOCALHOST,
            cmd,
            &[camera.local_addr()],
            Duration::from_secs(3),
        )
        .unwrap();
        assert_eq!(device.mac, mac);
        assert_eq!(device.current_ip, Ipv4Addr::new(127, 0, 0, 9));
        assert_eq!(device.current_gateway, Ipv4Addr::new(127, 0, 0, 254));
        assert!(device.is_in_interface_subnet());
        assert_eq!(
            camera.peek_register(offset::CURRENT_SUBNET_MASK),
            u32::from(Ipv4Addr::new(255, 0, 0, 0))
        );
    }

    #[test]
    fn force_ip_for_another_mac_times_out() {
        let camera = aravis_port_fakecamera::FakeCamera::start(Default::default()).unwrap();
        let cmd = ForceIpCmd {
            mac: MacAddress::new([0x02, 0, 0, 0, 0, 0x99]),
            ip: Ipv4Addr::new(127, 0, 0, 9),
            subnet_mask: Ipv4Addr::new(255, 0, 0, 0),
            gateway: Ipv4Addr::UNSPECIFIED,
        };
        let err = force_ip_via(
            Ipv4Addr::LOCALHOST,
            cmd,
            &[camera.local_addr()],
            Duration::from_millis(400),
        )
        .unwrap_err();
        assert!(
            matches!(&err, Error::Io(e) if e.kind() == std::io::ErrorKind::TimedOut),
            "{err}"
        );
        assert_eq!(
            camera.peek_register(offset::CURRENT_IP),
            u32::from(Ipv4Addr::LOCALHOST)
        );
    }

    #[test]
    fn force_ip_to_the_unspecified_address_is_refused() {
        let cmd = ForceIpCmd {
            mac: MacAddress::new([0x02, 0, 0, 0, 0, 0x99]),
            ip: Ipv4Addr::UNSPECIFIED,
            subnet_mask: Ipv4Addr::UNSPECIFIED,
            gateway: Ipv4Addr::UNSPECIFIED,
        };
        assert!(force_ip_via(Ipv4Addr::LOCALHOST, cmd, &[], Duration::from_secs(1)).is_err());
    }
}
