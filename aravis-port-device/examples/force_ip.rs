//! Give a camera a new IP address, for example one whose address isn't in its interface's
//! subnet (which `discover` reports).
//!
//! `cargo run -p aravis-port-device --example force_ip -- <mac> <ip> <netmask> [gateway] [--persistent]`
//!
//! - `<mac>`: the camera's MAC, as `discover` prints it (`02:ca:fe:af:fe:31`).
//! - `<ip> <netmask> [gateway]`: the new address; the gateway defaults to `0.0.0.0`.
//! - `--persistent`: also store the address as the camera's persistent IP, so it survives a
//!   restart. Without it, the camera returns to its old configuration when it restarts.

use std::net::{Ipv4Addr, SocketAddrV4};
use std::time::Duration;

use aravis_port_device::net::{discover, force_ip, DiscoveryOptions};
use aravis_port_device::{Device, DeviceConfig};

fn main() {
    let persistent = std::env::args().any(|a| a == "--persistent");
    let args: Vec<String> = std::env::args()
        .skip(1)
        .filter(|a| a != "--persistent")
        .collect();
    if args.len() < 3 {
        eprintln!("usage: force_ip <mac> <ip> <netmask> [gateway] [--persistent]");
        std::process::exit(2);
    }
    let mac: aravis_port_core::MacAddress = args[0].parse().expect("invalid MAC");
    let ip: Ipv4Addr = args[1].parse().expect("invalid IP address");
    let netmask: Ipv4Addr = args[2].parse().expect("invalid netmask");
    let gateway: Ipv4Addr = args.get(3).map_or(Ipv4Addr::UNSPECIFIED, |g| {
        g.parse().expect("invalid gateway")
    });

    let devices = discover(&DiscoveryOptions::all_interfaces(Duration::from_millis(
        1500,
    )))
    .expect("discovery failed");
    let Some(device) = devices.iter().find(|d| d.mac == mac) else {
        eprintln!("no device with MAC {mac} found");
        std::process::exit(1);
    };
    println!(
        "found {} at {}/{} via {}",
        device.id, device.current_ip, device.current_subnet_mask, device.interface_addr
    );

    let device =
        force_ip(device, ip, netmask, gateway, Duration::from_secs(5)).expect("ForceIP failed");
    println!(
        "{} now at {}/{} (in the interface's subnet: {})",
        device.id,
        device.current_ip,
        device.current_subnet_mask,
        device.is_in_interface_subnet()
    );

    if persistent {
        let connected = Device::connect(SocketAddrV4::new(ip, 3956), DeviceConfig::default())
            .expect("connecting to the new address failed");
        connected
            .set_persistent_ip(ip, netmask, gateway)
            .expect("storing the persistent IP failed");
        println!("stored {ip}/{netmask} gateway {gateway} as the persistent IP");
    }
}
