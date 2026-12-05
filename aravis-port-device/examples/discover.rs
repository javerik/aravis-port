//! Manual discovery smoke test.
//!
//! - `cargo run -p aravis-port-device --example discover` lists the local interfaces and
//!   discovers through all of them.
//! - `cargo run -p aravis-port-device --example discover -- 169.254.1.1 169.254.255.255`
//!   discovers through one bind address, with an optional directed broadcast address.

use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

use aravis_port_device::net::{discover, interfaces, DiscoveryOptions};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let timeout = Duration::from_millis(1500);

    let opts = match args.get(1) {
        Some(bind) => {
            let bind_addr: Ipv4Addr = bind.parse().expect("invalid bind address");
            let directed_broadcast: Option<Ipv4Addr> = args
                .get(2)
                .map(|s| s.parse().expect("invalid broadcast address"));
            DiscoveryOptions {
                bind_addrs: vec![(bind_addr, directed_broadcast)],
                timeout,
            }
        }
        None => {
            match interfaces() {
                Ok(found) => {
                    println!("{} local interface address(es):", found.len());
                    for i in &found {
                        println!(
                            "  {:<16} {}/{} broadcast {}",
                            i.name.as_deref().unwrap_or("-"),
                            i.addr,
                            i.netmask,
                            i.broadcast.map_or("-".to_string(), |b| b.to_string())
                        );
                    }
                }
                Err(e) => println!("can't list interfaces: {e}"),
            }
            DiscoveryOptions::all_interfaces(timeout)
        }
    };

    let start = Instant::now();
    let devices = discover(&opts).expect("discovery failed");
    println!(
        "found {} device(s) in {:.2?}:",
        devices.len(),
        start.elapsed()
    );
    for d in devices {
        println!(
            "  id={} manufacturer={:?} model={:?} serial={:?} version={:?} mac={} ip={}/{} via {}{}",
            d.id,
            d.manufacturer,
            d.model,
            d.serial,
            d.version,
            d.mac,
            d.current_ip,
            d.current_subnet_mask,
            d.interface_addr,
            if d.is_in_interface_subnet() {
                ""
            } else {
                " -- NOT in the interface's subnet, fix with the force_ip example"
            }
        );
    }
}
