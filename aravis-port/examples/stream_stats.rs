//! Live-hardware stream check: streams for a fixed time with the zero-copy channel API, returns
//! every buffer at once (no processing), and prints what arrived next to the receiver's
//! [`StreamStatistics`], to tell network loss from receiver-side loss (rustcamserve#144).
//!
//! `cargo run --release -p aravis-port --example stream_stats -- <camera-ip> [packet-size|camera] [seconds] [buffers]`
//!
//! - `packet-size`: `GevSCPSPacketSize` to stream with, or `camera` (default) for the device's
//!   current value.
//! - `seconds`: how long to stream (default 30).
//! - `buffers`: buffer pool size (default 4, what `Camera` allocates; more are added on top).
//!
//! Columns: `lost` counts gaps in the delivered frame ids (duplicates removed), `id_backwards`
//! frames delivered with a lower id than the frame before them.

use std::collections::{BTreeMap, HashSet};
use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

use aravis_port::memory::Buffer;
use aravis_port::prelude::*;

const USAGE: &str = "usage: stream_stats <camera-ip> [packet-size|camera] [seconds] [buffers]";
const CAMERA_POOL: usize = 4;

fn main() -> Result<()> {
    env_logger::init();
    let mut args = std::env::args().skip(1);
    let ip: Ipv4Addr = args.next().expect(USAGE).parse().expect(USAGE);
    let packet_size = args.next().filter(|a| a != "camera");
    let seconds: u64 = args.next().map_or(30, |a| a.parse().expect(USAGE));
    let buffers: usize = args.next().map_or(CAMERA_POOL, |a| a.parse().expect(USAGE));

    let camera = Camera::connect(ip)?;
    let packet_size = match packet_size {
        Some(size) => size.parse().expect(USAGE),
        None => camera.stream_packet_size()?,
    };
    let (handle, pool) = camera.start_stream_channel_with_config(StreamConfig {
        packet_size,
        ..StreamConfig::default()
    })?;
    // `PayloadSize` as the stream set it up (it may depend on the packet size).
    let payload_size: i64 = camera.read("PayloadSize")?;
    for _ in CAMERA_POOL..buffers {
        pool.push_buffer(Buffer::new(payload_size.max(0) as usize));
    }
    println!(
        "{ip}: packet size {packet_size}, PayloadSize {payload_size}, {buffers} buffers, {seconds} s"
    );

    let mut frames = 0u64;
    let mut bytes = 0u64;
    let mut by_status: BTreeMap<String, u64> = BTreeMap::new();
    let mut ids = HashSet::new();
    let mut unwrapped: Option<(u64, i64)> = None; // (last raw id, its unwrapped value)
    let (mut first, mut last) = (i64::MAX, i64::MIN);
    let mut id_backwards = 0u64;
    let mut pop_timeouts = 0u64;

    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(seconds) {
        let Some(buf) = pool.timeout_pop_buffer(Duration::from_millis(3000)) else {
            pop_timeouts += 1;
            continue;
        };
        frames += 1;
        bytes += buf.data().len() as u64;
        if buf.status != BufferStatus::Success {
            *by_status.entry(format!("{:?}", buf.status)).or_default() += 1;
        }
        let id = match unwrapped {
            None => buf.frame_id as i64,
            Some((raw, value)) => value + id_delta(buf.frame_id, raw),
        };
        if unwrapped.is_some_and(|(_, value)| id < value) {
            id_backwards += 1;
        }
        unwrapped = Some((buf.frame_id, id));
        ids.insert(id);
        first = first.min(id);
        last = last.max(id);
        pool.push_buffer(buf);
    }
    let elapsed = start.elapsed().as_secs_f64();
    let stats = handle.statistics();
    camera.stop_stream(handle)?;

    let incomplete: u64 = by_status.values().sum();
    let lost = if ids.is_empty() {
        0
    } else {
        (last - first + 1) as u64 - ids.len() as u64
    };
    println!(
        "frames {frames}  fps {:.1}  MiB/s {:.1}  incomplete {incomplete} {by_status:?}  lost {lost}  \
         id_backwards {id_backwards}  pop timeouts {pop_timeouts}",
        frames as f64 / elapsed,
        bytes as f64 / elapsed / (1024.0 * 1024.0),
    );
    println!("{stats:#?}");
    Ok(())
}

/// Signed distance between two consecutive delivered frame ids. Standard GVSP ids are 16-bit
/// and wrap; when both fit in 16 bits and are more than half the range apart, that's a wrap.
fn id_delta(id: u64, previous: u64) -> i64 {
    let delta = id.wrapping_sub(previous) as i64;
    if id <= 0xffff && previous <= 0xffff && delta.unsigned_abs() > 0x8000 {
        i64::from((id as u16).wrapping_sub(previous as u16) as i16)
    } else {
        delta
    }
}
