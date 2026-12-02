use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;

use aravis_port_core::gvcp::PacketResend;
use aravis_port_core::gvsp::{ContentType, GvspHeader, GvspStatus, LeaderPayload, MultipartBlock};
use aravis_port_core::memory::{Buffer, BufferPoolStreamSide, BufferStatus, PayloadType};

use crate::config::StreamConfig;
use crate::stats::{add, bump, StatsCounters};
use crate::ResendRequester;

const STATUS_LEN: usize = 2;
const STANDARD_HEADER_LEN: usize = 6;
const EXTENDED_HEADER_LEN: usize = 18;

/// A packet of a frame that has no open assembly and is up to this many ids behind the last
/// frame started (inclusive of that frame itself, exclusive of the threshold) belongs to a frame
/// that was already closed, or one that is hopelessly late: it is discarded, as Aravis does
/// (`ARV_GV_STREAM_DISCARD_LATE_FRAME_THRESHOLD`). Typical sources are a resend answer arriving
/// after its frame completed or was force-closed, and a duplicated packet. Opening a frame for
/// it instead would deliver a second, leaderless buffer under an id already delivered, as a
/// `Timeout` once `frame_retention` expires (rustcamserve#144). An id further behind than this is
/// taken as a restart of the device's frame counter and starts a new frame.
const LATE_FRAME_THRESHOLD: i64 = 100;

/// Signed distance from frame id `from` to `to`: positive when `to` is newer. Standard GVSP
/// frame ids are 16 bits wide and wrap (65535 → 0/1), so their distance is the wrapping 16-bit
/// difference read as signed; extended ids are 64 bits and use the 64-bit one.
fn frame_id_distance(to: u64, from: u64, extended: bool) -> i64 {
    if extended {
        to.wrapping_sub(from) as i64
    } else {
        i64::from((to as u16).wrapping_sub(from as u16) as i16)
    }
}

/// `GevSCPSPacketSize` counts the whole datagram as it appears on the wire, so the IP and UDP
/// headers come out of the same budget as the GVSP payload — confirmed against the live
/// C5-2040-GigE, which at `GevSCPSPacketSize = 1400` sends 1364-byte payloads
/// (1400 - 20 - 8 - 8). Omitting these 28 bytes makes every payload offset drift by 28 per
/// packet, which silently interleaves zero gaps through the image rather than failing.
const IP_HEADER_LEN: usize = 20;
const UDP_HEADER_LEN: usize = 8;

fn per_packet_capacity(packet_size: u16, extended: bool) -> usize {
    let overhead = IP_HEADER_LEN
        + UDP_HEADER_LEN
        + STATUS_LEN
        + if extended {
            EXTENDED_HEADER_LEN
        } else {
            STANDARD_HEADER_LEN
        };
    (packet_size as usize).saturating_sub(overhead).max(1)
}

struct PacketSlot {
    received: bool,
    /// A resend was requested for this packet (for [`crate::StreamStatistics::packets_resent`]).
    requested: bool,
    deadline: Instant,
}

struct FrameAssembly {
    extended: bool,
    buffer: Buffer,
    /// The buffer's allocated size (the device's `PayloadSize`). Multi-part blocks carry their
    /// own offsets, and are clipped to this rather than growing the buffer to whatever size a
    /// packet claims.
    allocated_size: usize,
    /// Stride between consecutive payload packets' offsets. Seeded from
    /// [`per_packet_capacity`] and then corrected to the observed length of packet 1, which is
    /// authoritative: every payload packet but the last is full-size, so packet 1 is full-size
    /// whenever the frame has more than one payload packet — and when it's the only one, the
    /// stride is never used.
    packet_capacity: usize,
    /// How many payload packets have been written into `buffer` so far. Used to tell whether a
    /// late stride correction can still be applied safely.
    payloads_placed: usize,
    /// Set when a stride correction arrived too late to apply, meaning the assembled bytes are
    /// misaligned. Sticky, and forced onto the buffer at close time even if the frame otherwise
    /// looks complete — the packets all arrived, they just can't be laid out correctly.
    size_mismatch: bool,
    /// Grows on demand as packet ids are observed; index == GVSP packet id (0 = leader).
    slots: Vec<PacketSlot>,
    trailer_packet_id: Option<usize>,
    last_valid_contiguous: i64,
    resend_requests_sent: usize,
    last_packet_time: Instant,
    disable_resend: bool,
}

impl FrameAssembly {
    fn new(
        frame_id: u64,
        extended: bool,
        mut buffer: Buffer,
        packet_capacity: usize,
        now: Instant,
    ) -> Self {
        let allocated_size = buffer.data().len().max(buffer.data_mut().capacity());
        buffer.reset_for_reuse();
        buffer.frame_id = frame_id;
        buffer.status = BufferStatus::Filling;
        Self {
            extended,
            buffer,
            allocated_size,
            packet_capacity,
            payloads_placed: 0,
            size_mismatch: false,
            slots: Vec::new(),
            trailer_packet_id: None,
            last_valid_contiguous: -1,
            resend_requests_sent: 0,
            last_packet_time: now,
            disable_resend: false,
        }
    }

    fn ensure_slot(&mut self, packet_id: usize, now: Instant, cfg: &StreamConfig) {
        while self.slots.len() <= packet_id {
            self.slots.push(PacketSlot {
                received: false,
                requested: false,
                deadline: now + cfg.initial_packet_timeout,
            });
        }
    }

    fn recompute_last_valid_contiguous(&mut self) {
        let mut i = (self.last_valid_contiguous + 1) as usize;
        while i < self.slots.len() && self.slots[i].received {
            i += 1;
        }
        self.last_valid_contiguous = i as i64 - 1;
    }

    /// What an incomplete frame got and missed, for the debug log when it is closed.
    fn describe_gaps(&self) -> String {
        let mut missing = Vec::new();
        let mut i = 0;
        while i < self.slots.len() {
            if self.slots[i].received {
                i += 1;
                continue;
            }
            let start = i;
            while i < self.slots.len() && !self.slots[i].received {
                i += 1;
            }
            missing.push(if i - 1 == start {
                format!("{start}")
            } else {
                format!("{start}-{}", i - 1)
            });
        }
        format!(
            "leader {}, trailer {}, highest packet {}, missing [{}], resend requests for {} packet(s){}",
            if self.slots.first().is_some_and(|s| s.received) { "yes" } else { "no" },
            match self.trailer_packet_id {
                Some(t) => format!("at {t}"),
                None => "no".to_string(),
            },
            self.slots.len() as i64 - 1,
            missing.join(", "),
            self.resend_requests_sent,
            if self.disable_resend { ", resends disabled (error packet)" } else { "" },
        )
    }

    fn is_complete(&self) -> bool {
        match self.trailer_packet_id {
            Some(t) => self.last_valid_contiguous >= t as i64,
            None => false,
        }
    }

    fn ingest(
        &mut self,
        status: GvspStatus,
        header: &GvspHeader,
        payload: &[u8],
        now: Instant,
        cfg: &StreamConfig,
        stats: &StatsCounters,
    ) {
        self.last_packet_time = now;
        if status.is_error() {
            bump(&stats.packets_error);
            // Typically a resend answered with "packet unavailable" (already evicted from the
            // device's send buffer): requesting it again would never succeed, so stop trying for
            // this frame. Such a packet carries no data, so it must not fill its slot either —
            // counting it as received would close the frame as complete with a gap or a short
            // tail (seen on the live C6 at 7960 when the last payload packet was lost). The frame
            // closes as MissingPackets instead, as in Aravis, which skips error packets entirely.
            self.disable_resend = true;
            return;
        }

        let packet_id = header.packet_id() as usize;
        self.ensure_slot(packet_id, now, cfg);
        if self.slots[packet_id].received {
            // A duplicate, e.g. both the original and a resent copy arrived: its data is already
            // in place, and a second copy must not rerun the stride correction or the leader.
            bump(&stats.packets_duplicate);
            return;
        }
        if self.slots[packet_id].requested {
            bump(&stats.packets_resent);
        }

        match header.content_type() {
            ContentType::Leader => {
                if let Ok(leader) = LeaderPayload::decode(payload) {
                    self.buffer.payload_type = match leader.kind() {
                        aravis_port_core::gvsp::PayloadKind::Image => PayloadType::Image,
                        aravis_port_core::gvsp::PayloadKind::ChunkData => PayloadType::ChunkData,
                        aravis_port_core::gvsp::PayloadKind::RawData => PayloadType::RawData,
                        aravis_port_core::gvsp::PayloadKind::Multipart => PayloadType::Multipart,
                        _ => PayloadType::Unknown,
                    };
                    self.buffer.timestamp_ns = leader.timestamp;
                    if let Some(img) = leader.image {
                        self.buffer.image = Some(aravis_port_core::memory::ImageInfo {
                            pixel_format: img.pixel_format,
                            width: img.width,
                            height: img.height,
                            x_offset: img.x_offset,
                            y_offset: img.y_offset,
                        });
                    }
                }
                self.slots[packet_id].received = true;
            }
            ContentType::Trailer => {
                self.trailer_packet_id = Some(packet_id);
                self.slots[packet_id].received = true;
            }
            ContentType::Payload => {
                if packet_id >= 1 {
                    // Packet 1 is authoritative for the stride (see `packet_capacity`). Cameras
                    // vary in how they account for header overhead against
                    // `GevSCPSPacketSize`, so trust what actually arrived over the computed
                    // estimate. In the normal in-order case nothing has been placed yet and the
                    // correction is free; if packets got reordered ahead of packet 1 and the
                    // stride was wrong, the already-written offsets cannot be fixed after the
                    // fact, so fail the frame loudly instead of returning interleaved zeros.
                    if packet_id == 1 && payload.len() != self.packet_capacity {
                        if self.payloads_placed == 0 {
                            log::debug!(
                                "correcting payload stride from {} to {} (observed on packet 1)",
                                self.packet_capacity,
                                payload.len()
                            );
                            self.packet_capacity = payload.len();
                        } else {
                            log::warn!(
                                "payload stride {} disagrees with packet 1's {} after {} packet(s) already placed; \
                                 failing frame {}",
                                self.packet_capacity,
                                payload.len(),
                                self.payloads_placed,
                                self.buffer.frame_id
                            );
                            self.size_mismatch = true;
                        }
                    }
                    let offset = (packet_id - 1) * self.packet_capacity;
                    let end = offset + payload.len();
                    if self.buffer.data().len() < end {
                        self.buffer.data_mut().resize(end, 0);
                    }
                    self.buffer.data_mut()[offset..end].copy_from_slice(payload);
                    self.payloads_placed += 1;
                }
                self.slots[packet_id].received = true;
            }
            ContentType::Multipart => {
                match MultipartBlock::decode(payload) {
                    Ok((block, data)) => {
                        match usize::try_from(block.offset) {
                            // The final block of a frame may be padded to a full packet (confirmed
                            // on the live C6-2040-GigE at GevSCPSPacketSize 1000: 432 bytes past
                            // PayloadSize), so bytes beyond the buffer are dropped as padding
                            // rather than dropping the whole block and its real data with them.
                            Ok(offset) if offset < self.allocated_size => {
                                let end = offset + data.len().min(self.allocated_size - offset);
                                if self.buffer.data().len() < end {
                                    self.buffer.data_mut().resize(end, 0);
                                }
                                self.buffer.data_mut()[offset..end]
                                    .copy_from_slice(&data[..end - offset]);
                            }
                            _ => {
                                log::warn!(
                                    "multi-part block at offset {} ({} bytes) starts past the {}-byte buffer; failing frame {}",
                                    block.offset,
                                    data.len(),
                                    self.allocated_size,
                                    self.buffer.frame_id
                                );
                                self.size_mismatch = true;
                            }
                        }
                    }
                    Err(_) => self.size_mismatch = true,
                }
                self.slots[packet_id].received = true;
            }
            _ => {}
        }
        self.recompute_last_valid_contiguous();
    }

    fn missing_check(
        &mut self,
        frame_id: u64,
        requester: &mut dyn ResendRequester,
        cfg: &StreamConfig,
        now: Instant,
        stats: &StatsCounters,
    ) {
        if self.disable_resend {
            return;
        }
        // A ratio of exactly 0 means "never resend" and must floor to a hard 0 cap; any positive
        // ratio must allow at least one resend attempt even on a frame with only a handful of
        // tracked slots — naively flooring `n_slots * ratio` would otherwise round tiny frames
        // down to 0 and silently suppress all resends.
        let cap = if cfg.packet_request_ratio <= 0.0 {
            0
        } else {
            ((self.slots.len() as f32 * cfg.packet_request_ratio) as usize).max(1)
        };
        let start = (self.last_valid_contiguous + 1) as usize;
        let mut run_start: Option<usize> = None;
        let mut i = start;
        while i < self.slots.len() {
            let missing = !self.slots[i].received && now > self.slots[i].deadline;
            if missing {
                run_start.get_or_insert(i);
            } else if let Some(rs) = run_start.take() {
                self.request_resend_run(frame_id, rs, i - 1, requester, cfg, cap, now, stats);
            }
            i += 1;
        }
        if let Some(rs) = run_start {
            self.request_resend_run(
                frame_id,
                rs,
                self.slots.len() - 1,
                requester,
                cfg,
                cap,
                now,
                stats,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn request_resend_run(
        &mut self,
        frame_id: u64,
        first: usize,
        last: usize,
        requester: &mut dyn ResendRequester,
        cfg: &StreamConfig,
        cap: usize,
        now: Instant,
        stats: &StatsCounters,
    ) {
        if self.resend_requests_sent >= cap {
            return;
        }
        let resend = if self.extended {
            PacketResend::Extended {
                frame_id,
                first_block: first as u32,
                last_block: last as u32,
            }
        } else {
            PacketResend::Standard {
                frame_id: frame_id as u32,
                first_block: first as u32,
                last_block: last as u32,
            }
        };
        requester.request_resend(resend);
        bump(&stats.resend_requests);
        add(&stats.resend_packets_requested, (last - first + 1) as u64);
        let new_deadline = now + cfg.packet_timeout;
        for slot in &mut self.slots[first..=last] {
            slot.deadline = new_deadline;
            slot.requested = true;
        }
        self.resend_requests_sent += last - first + 1;
    }
}

/// Tracks in-flight frames across a GVSP stream, reassembling out-of-order packets, requesting
/// resends for gaps, and closing frames as complete/timed-out/superseded.
pub struct Reassembler {
    frames: BTreeMap<u64, FrameAssembly>,
    cfg: StreamConfig,
    /// The id of the frame most recently started (given a buffer), `None` before the first one.
    last_frame_id: Option<u64>,
    stats: Arc<StatsCounters>,
    /// When every open frame was last checked for overdue packets (see [`Self::sweep_missing`]).
    last_sweep: Option<Instant>,
}

impl Reassembler {
    pub fn new(cfg: StreamConfig) -> Self {
        Self {
            frames: BTreeMap::new(),
            cfg,
            last_frame_id: None,
            stats: Arc::default(),
            last_sweep: None,
        }
    }

    /// The live counters, to share with whoever reads the statistics while this runs.
    pub(crate) fn counters(&self) -> Arc<StatsCounters> {
        Arc::clone(&self.stats)
    }

    /// A snapshot of the counters.
    #[cfg(test)]
    fn statistics(&self) -> crate::StreamStatistics {
        self.stats.snapshot()
    }

    /// Whether a packet of `frame_id`, which has no open assembly, belongs to a frame already
    /// closed or too late to start (see [`LATE_FRAME_THRESHOLD`]).
    fn is_late(&self, frame_id: u64, extended: bool) -> bool {
        self.last_frame_id.is_some_and(|last| {
            let distance = frame_id_distance(frame_id, last, extended);
            distance <= 0 && distance > -LATE_FRAME_THRESHOLD
        })
    }

    /// Feed one parsed GVSP datagram in. Returns any buffers that closed as a direct result
    /// (usually at most one, but resend-triggered supersession can close more).
    pub fn process_packet(
        &mut self,
        status: GvspStatus,
        header: GvspHeader,
        payload: &[u8],
        pool: &BufferPoolStreamSide,
        requester: &mut dyn ResendRequester,
        now: Instant,
    ) -> Vec<Buffer> {
        let frame_id = header.frame_id();
        bump(&self.stats.packets_received);

        if !self.frames.contains_key(&frame_id) {
            let extended = header.is_extended();
            if self.is_late(frame_id, extended) {
                log::debug!(
                    "discarding packet {} ({:?}, {:?}) of frame {frame_id}: already closed or late (last frame started: {:?})",
                    header.packet_id(),
                    header.content_type(),
                    status,
                    self.last_frame_id
                );
                bump(&self.stats.packets_late);
                return Vec::new();
            }
            let Some(buffer) = pool.pop_input_buffer() else {
                // Buffer-pool underrun: drop this frame's data.
                bump(&self.stats.packets_without_buffer);
                return Vec::new();
            };
            if header.content_type() != ContentType::Leader {
                bump(&self.stats.frames_without_leader);
            }
            let capacity = per_packet_capacity(self.cfg.packet_size, extended);
            self.frames.insert(
                frame_id,
                FrameAssembly::new(frame_id, extended, buffer, capacity, now),
            );
            self.last_frame_id = Some(frame_id);
        }

        if let Some(frame) = self.frames.get_mut(&frame_id) {
            frame.ingest(status, &header, payload, now, &self.cfg, &self.stats);
            frame.missing_check(frame_id, requester, &self.cfg, now, &self.stats);
        }
        if self
            .last_sweep
            .is_none_or(|t| now.saturating_duration_since(t) >= self.cfg.initial_packet_timeout)
        {
            self.sweep_missing(requester, now);
        }

        self.close_ready_frames(now)
    }

    /// Checks every open frame for overdue packets and requests them. A frame's own packets only
    /// check that frame, so a gap shortly before its trailer, not yet overdue when the trailer
    /// arrives, would otherwise never be requested while packets of newer frames keep the socket
    /// busy (the receiver only calls [`Self::tick`] after an idle poll). The frame then sat out
    /// `frame_retention` and closed as `MissingPackets` (seen on the AT C7 at ~296 MiB/s,
    /// rustcamserve#148). Called from [`Self::process_packet`] at most once per
    /// `initial_packet_timeout`, and from [`Self::tick`].
    fn sweep_missing(&mut self, requester: &mut dyn ResendRequester, now: Instant) {
        self.last_sweep = Some(now);
        for (&id, frame) in self.frames.iter_mut() {
            frame.missing_check(id, requester, &self.cfg, now, &self.stats);
        }
    }

    /// Age out stalled frames even without new packet arrivals; call periodically (e.g. on a
    /// receive-timeout tick).
    pub fn tick(&mut self, requester: &mut dyn ResendRequester, now: Instant) -> Vec<Buffer> {
        self.sweep_missing(requester, now);
        self.close_ready_frames(now)
    }

    fn close_ready_frames(&mut self, now: Instant) -> Vec<Buffer> {
        let ids: Vec<u64> = self.frames.keys().copied().collect();
        let mut to_close = Vec::new();
        for (rank, &id) in ids.iter().enumerate() {
            let frame = self.frames.get(&id).unwrap();
            let newer_count = ids.len() - 1 - rank;
            if frame.is_complete() {
                to_close.push((id, BufferStatus::Success, ""));
            } else if now.saturating_duration_since(frame.last_packet_time)
                >= self.cfg.frame_retention
            {
                // Only the leader (or nothing) ever arrived -> Timeout (the transfer never
                // really started); some payload arrived but the frame is still incomplete ->
                // MissingPackets (an actual mid-transfer loss).
                let status = if frame.last_valid_contiguous <= 0 {
                    BufferStatus::Timeout
                } else {
                    BufferStatus::MissingPackets
                };
                to_close.push((id, status, "frame retention expired"));
            } else if newer_count >= 2 {
                to_close.push((id, BufferStatus::MissingPackets, "two newer frames open"));
            }
        }

        let mut closed = Vec::with_capacity(to_close.len());
        for (id, status, reason) in to_close {
            if let Some(mut frame) = self.frames.remove(&id) {
                if status != BufferStatus::Success {
                    log::debug!(
                        "closing frame {id} as {status:?} ({reason}): {}",
                        frame.describe_gaps()
                    );
                }
                frame.buffer.status = if frame.size_mismatch {
                    BufferStatus::SizeMismatch
                } else {
                    status
                };
                bump(match frame.buffer.status {
                    BufferStatus::Success => &self.stats.frames_completed,
                    BufferStatus::Timeout => &self.stats.frames_timeout,
                    BufferStatus::SizeMismatch => &self.stats.frames_size_mismatch,
                    _ => &self.stats.frames_missing_packets,
                });
                closed.push(frame.buffer);
            }
        }
        closed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stats::StreamStatistics;
    use aravis_port_core::gvsp::{ContentType, GvspHeader, GvspStatus, ImageInfos, PayloadKind};
    use aravis_port_core::memory::new_buffer_pool;
    use aravis_port_core::memory::PayloadType;

    struct MockRequester {
        requests: Vec<PacketResend>,
    }
    impl ResendRequester for MockRequester {
        fn request_resend(&mut self, r: PacketResend) {
            self.requests.push(r);
        }
    }

    fn leader_bytes(image: bool) -> Vec<u8> {
        let payload = LeaderPayload {
            flags: 0,
            payload_type: PayloadKind::Image.to_u16(),
            timestamp: 1,
            image: image.then_some(ImageInfos {
                pixel_format: 0x0101_0001,
                width: 4,
                height: 1,
                x_offset: 0,
                y_offset: 0,
                x_padding: 0,
                y_padding: 0,
            }),
        };
        payload.encode()
    }

    fn trailer_bytes() -> Vec<u8> {
        aravis_port_core::gvsp::TrailerPayload {
            payload_type: 1,
            data0: 1,
        }
        .encode()
    }

    fn header(frame_id: u64, content_type: ContentType, packet_id: u32) -> GvspHeader {
        GvspHeader::Standard {
            frame_id: frame_id as u16,
            content_type,
            packet_id,
        }
    }

    #[test]
    fn payload_stride_accounts_for_ip_and_udp_headers() {
        // `GevSCPSPacketSize` budgets the whole wire datagram, so IP (20) and UDP (8) come out
        // of it alongside the GVSP header. Verified against the live C5-2040-GigE: at 1400 it
        // sends 1364-byte payloads.
        assert_eq!(per_packet_capacity(1400, false), 1364);
        assert_eq!(per_packet_capacity(1500, false), 1464);
        assert_eq!(per_packet_capacity(1400, true), 1352);
        // Degenerate sizes that can't even cover the headers must still yield a usable stride.
        assert_eq!(per_packet_capacity(12, false), 1);
    }

    #[test]
    fn stride_is_corrected_from_packet_one_when_the_estimate_is_wrong() {
        // Estimate says 4 bytes/packet, but the camera actually sends 6. Packet 1 is
        // authoritative, so the frame must still assemble contiguously with no zero gaps.
        let cfg = StreamConfig {
            packet_size: 40,
            ..StreamConfig::default()
        };
        let mut reassembler = Reassembler::new(cfg);
        let (_user, stream) = new_buffer_pool(2, 64);
        let mut requester = MockRequester {
            requests: Vec::new(),
        };
        let now = Instant::now();

        let leader = leader_bytes(true);
        reassembler.process_packet(
            GvspStatus::Success,
            header(1, ContentType::Leader, 0),
            &leader,
            &stream,
            &mut requester,
            now,
        );
        for (packet_id, payload) in [(1u32, b"AAAAAA".to_vec()), (2, b"BBBBBB".to_vec())] {
            reassembler.process_packet(
                GvspStatus::Success,
                header(1, ContentType::Payload, packet_id),
                &payload,
                &stream,
                &mut requester,
                now,
            );
        }
        let trailer = trailer_bytes();
        let closed = reassembler.process_packet(
            GvspStatus::Success,
            header(1, ContentType::Trailer, 3),
            &trailer,
            &stream,
            &mut requester,
            now,
        );

        assert_eq!(closed.len(), 1);
        assert_eq!(
            closed[0].status,
            aravis_port_core::memory::BufferStatus::Success
        );
        assert_eq!(closed[0].data(), b"AAAAAABBBBBB");
    }

    #[test]
    fn a_late_stride_correction_fails_the_frame_rather_than_misaligning_it() {
        // Same wrong estimate, but packet 2 lands before packet 1, so by the time the true
        // stride is known packet 2 is already at the wrong offset and can't be moved. The frame
        // must report SizeMismatch rather than hand back interleaved zeros.
        let cfg = StreamConfig {
            packet_size: 40,
            ..StreamConfig::default()
        };
        let mut reassembler = Reassembler::new(cfg);
        let (_user, stream) = new_buffer_pool(2, 64);
        let mut requester = MockRequester {
            requests: Vec::new(),
        };
        let now = Instant::now();

        let leader = leader_bytes(true);
        reassembler.process_packet(
            GvspStatus::Success,
            header(1, ContentType::Leader, 0),
            &leader,
            &stream,
            &mut requester,
            now,
        );
        for (packet_id, payload) in [(2u32, b"BBBBBB".to_vec()), (1, b"AAAAAA".to_vec())] {
            reassembler.process_packet(
                GvspStatus::Success,
                header(1, ContentType::Payload, packet_id),
                &payload,
                &stream,
                &mut requester,
                now,
            );
        }
        let trailer = trailer_bytes();
        let closed = reassembler.process_packet(
            GvspStatus::Success,
            header(1, ContentType::Trailer, 3),
            &trailer,
            &stream,
            &mut requester,
            now,
        );

        assert_eq!(closed.len(), 1);
        assert_eq!(
            closed[0].status,
            aravis_port_core::memory::BufferStatus::SizeMismatch
        );
    }

    fn multipart_leader_bytes(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = LeaderPayload {
            flags: 0,
            payload_type: PayloadKind::Multipart.to_u16(),
            timestamp: 1,
            image: None,
        }
        .encode();
        bytes.extend_from_slice(
            &aravis_port_core::gvsp::PartInfos {
                data_type: 1,
                length: (width * height) as u64,
                source_id: 0,
                additional_zones: 0,
                zone_directions: 0,
                data_purpose_id: 1,
                region_id: 0,
                image: ImageInfos {
                    pixel_format: 0x0108_0001,
                    width,
                    height,
                    x_offset: 0,
                    y_offset: 0,
                    x_padding: 0,
                    y_padding: 0,
                },
            }
            .encode(),
        );
        bytes
    }

    fn multipart_block(offset: u64, data: &[u8]) -> Vec<u8> {
        MultipartBlock {
            part_id: 0,
            zone_info: 0,
            offset,
        }
        .encode(data)
    }

    #[test]
    fn multipart_blocks_are_placed_at_their_explicit_offsets() {
        // Shaped like the live C6-2040-GigE's stream: a one-part multi-part payload whose data
        // packets carry byte offsets instead of relying on the packet-id stride (which, with the
        // 8-byte block prefix, differs from a generic payload packet's). Delivered out of order,
        // with padding after the final block's real data.
        let mut reassembler = Reassembler::new(StreamConfig::default());
        let (_user, stream) = new_buffer_pool(2, 8);
        let mut requester = MockRequester {
            requests: Vec::new(),
        };
        let now = Instant::now();

        let leader = multipart_leader_bytes(4, 2);
        reassembler.process_packet(
            GvspStatus::Success,
            header(1, ContentType::Leader, 0),
            &leader,
            &stream,
            &mut requester,
            now,
        );
        // The final block is padded past the 8-byte payload, as the C6 does at some packet sizes.
        let second = multipart_block(4, b"BBBBpadding");
        reassembler.process_packet(
            GvspStatus::Success,
            header(1, ContentType::Multipart, 2),
            &second,
            &stream,
            &mut requester,
            now,
        );
        let first = multipart_block(0, b"AAAA");
        reassembler.process_packet(
            GvspStatus::Success,
            header(1, ContentType::Multipart, 1),
            &first,
            &stream,
            &mut requester,
            now,
        );
        let trailer = trailer_bytes();
        let closed = reassembler.process_packet(
            GvspStatus::Success,
            header(1, ContentType::Trailer, 3),
            &trailer,
            &stream,
            &mut requester,
            now,
        );

        assert_eq!(closed.len(), 1);
        assert_eq!(
            closed[0].status,
            aravis_port_core::memory::BufferStatus::Success
        );
        assert_eq!(closed[0].payload_type, PayloadType::Multipart);
        assert_eq!(closed[0].data(), b"AAAABBBB");
        let image = closed[0].image.unwrap();
        assert_eq!((image.width, image.height), (4, 2));
    }

    #[test]
    fn a_multipart_block_past_the_buffer_fails_the_frame_instead_of_growing_it() {
        let mut reassembler = Reassembler::new(StreamConfig::default());
        let (_user, stream) = new_buffer_pool(2, 8);
        let mut requester = MockRequester {
            requests: Vec::new(),
        };
        let now = Instant::now();

        let leader = multipart_leader_bytes(4, 2);
        reassembler.process_packet(
            GvspStatus::Success,
            header(1, ContentType::Leader, 0),
            &leader,
            &stream,
            &mut requester,
            now,
        );
        let rogue = multipart_block(0x0000_ffff_0000_0000, b"XXXX");
        reassembler.process_packet(
            GvspStatus::Success,
            header(1, ContentType::Multipart, 1),
            &rogue,
            &stream,
            &mut requester,
            now,
        );
        let truncated = [0u8; 3];
        reassembler.process_packet(
            GvspStatus::Success,
            header(1, ContentType::Multipart, 2),
            &truncated,
            &stream,
            &mut requester,
            now,
        );
        let trailer = trailer_bytes();
        let closed = reassembler.process_packet(
            GvspStatus::Success,
            header(1, ContentType::Trailer, 3),
            &trailer,
            &stream,
            &mut requester,
            now,
        );

        assert_eq!(closed.len(), 1);
        assert_eq!(
            closed[0].status,
            aravis_port_core::memory::BufferStatus::SizeMismatch
        );
        assert!(closed[0].data().len() <= 8);
    }

    #[test]
    fn out_of_order_packets_still_complete_the_frame() {
        // packet_size chosen so the per-payload-packet capacity is exactly 4, matching this
        // test's 4-byte payload chunks: 20 (IP) + 8 (UDP) + 8 (GVSP status+header) + 4.
        let cfg = StreamConfig {
            packet_size: 40,
            ..StreamConfig::default()
        };
        let mut reassembler = Reassembler::new(cfg);
        let (_user, stream) = new_buffer_pool(2, 64);
        let mut requester = MockRequester {
            requests: Vec::new(),
        };
        let now = Instant::now();

        // Trailer (packet 3) arrives before leader (packet 0) and payloads (1, 2).
        let trailer = trailer_bytes();
        reassembler.process_packet(
            GvspStatus::Success,
            header(1, ContentType::Trailer, 3),
            &trailer,
            &stream,
            &mut requester,
            now,
        );
        let payload2 = b"BBBB".to_vec();
        reassembler.process_packet(
            GvspStatus::Success,
            header(1, ContentType::Payload, 2),
            &payload2,
            &stream,
            &mut requester,
            now,
        );
        let leader = leader_bytes(true);
        reassembler.process_packet(
            GvspStatus::Success,
            header(1, ContentType::Leader, 0),
            &leader,
            &stream,
            &mut requester,
            now,
        );
        let payload1 = b"AAAA".to_vec();
        let closed = reassembler.process_packet(
            GvspStatus::Success,
            header(1, ContentType::Payload, 1),
            &payload1,
            &stream,
            &mut requester,
            now,
        );

        assert_eq!(closed.len(), 1);
        assert_eq!(
            closed[0].status,
            aravis_port_core::memory::BufferStatus::Success
        );
        assert_eq!(closed[0].data(), b"AAAABBBB");
        assert_eq!(closed[0].image.unwrap().width, 4);
    }

    #[test]
    fn an_unavailable_packet_does_not_complete_the_frame() {
        // The last payload packet is lost and the device answers the resend with an error
        // packet and no data. The frame must not close as Success one packet short.
        let cfg = StreamConfig {
            packet_size: 40,
            initial_packet_timeout: std::time::Duration::from_millis(0),
            ..StreamConfig::default()
        };
        let mut reassembler = Reassembler::new(cfg);
        let (_user, stream) = new_buffer_pool(4, 64);
        let mut requester = MockRequester {
            requests: Vec::new(),
        };
        let now = Instant::now();

        let leader = leader_bytes(true);
        reassembler.process_packet(
            GvspStatus::Success,
            header(1, ContentType::Leader, 0),
            &leader,
            &stream,
            &mut requester,
            now,
        );
        reassembler.process_packet(
            GvspStatus::Success,
            header(1, ContentType::Payload, 1),
            b"AAAA",
            &stream,
            &mut requester,
            now,
        );
        let trailer = trailer_bytes();
        let closed = reassembler.process_packet(
            GvspStatus::Success,
            header(1, ContentType::Trailer, 3),
            &trailer,
            &stream,
            &mut requester,
            now,
        );
        assert!(closed.is_empty());
        let later = now + std::time::Duration::from_millis(5);
        reassembler.tick(&mut requester, later);
        assert_eq!(requester.requests.len(), 1);

        let closed = reassembler.process_packet(
            GvspStatus::Error(0x800c),
            header(1, ContentType::Payload, 2),
            &[],
            &stream,
            &mut requester,
            later,
        );
        assert!(
            closed.is_empty(),
            "closed {:?}",
            closed.iter().map(|b| b.status).collect::<Vec<_>>()
        );

        // No further resend for it (past the packet timeout, within the frame retention), and
        // two newer frames supersede it as incomplete.
        let later = later + std::time::Duration::from_millis(30);
        assert!(reassembler.tick(&mut requester, later).is_empty());
        assert_eq!(requester.requests.len(), 1);
        reassembler.process_packet(
            GvspStatus::Success,
            header(2, ContentType::Leader, 0),
            &leader,
            &stream,
            &mut requester,
            later,
        );
        let closed = reassembler.process_packet(
            GvspStatus::Success,
            header(3, ContentType::Leader, 0),
            &leader,
            &stream,
            &mut requester,
            later,
        );
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].frame_id, 1);
        assert_eq!(
            closed[0].status,
            aravis_port_core::memory::BufferStatus::MissingPackets
        );
    }

    #[test]
    fn an_unavailable_last_block_does_not_complete_a_multipart_frame() {
        // The live C6 (multi-part, extended ids) answered a resend of its last block with an
        // error packet typed as a plain payload packet. Placed at the generic stride, it padded
        // the frame to 396 * 7912 = 3133152 bytes of a 3072x1020 image and closed it as Success.
        let mut reassembler = Reassembler::new(StreamConfig::default());
        let (_user, stream) = new_buffer_pool(4, 8);
        let mut requester = MockRequester {
            requests: Vec::new(),
        };
        let now = Instant::now();

        let leader = multipart_leader_bytes(4, 2);
        reassembler.process_packet(
            GvspStatus::Success,
            header(1, ContentType::Leader, 0),
            &leader,
            &stream,
            &mut requester,
            now,
        );
        let first = multipart_block(0, b"AAAA");
        reassembler.process_packet(
            GvspStatus::Success,
            header(1, ContentType::Multipart, 1),
            &first,
            &stream,
            &mut requester,
            now,
        );
        let trailer = trailer_bytes();
        reassembler.process_packet(
            GvspStatus::Success,
            header(1, ContentType::Trailer, 3),
            &trailer,
            &stream,
            &mut requester,
            now,
        );
        let closed = reassembler.process_packet(
            GvspStatus::Error(0x800c),
            header(1, ContentType::Payload, 2),
            &[],
            &stream,
            &mut requester,
            now,
        );
        assert!(
            closed.is_empty(),
            "closed {:?}",
            closed
                .iter()
                .map(|b| (b.status, b.data().len()))
                .collect::<Vec<_>>()
        );

        let later = now + StreamConfig::default().frame_retention;
        let closed = reassembler.tick(&mut requester, later);
        assert_eq!(closed.len(), 1);
        assert_eq!(
            closed[0].status,
            aravis_port_core::memory::BufferStatus::MissingPackets
        );
    }

    #[test]
    fn a_withheld_middle_packet_triggers_exactly_one_resend_request() {
        let cfg = StreamConfig {
            initial_packet_timeout: std::time::Duration::from_millis(0),
            ..StreamConfig::default()
        };
        let mut reassembler = Reassembler::new(cfg);
        let (_user, stream) = new_buffer_pool(2, 64);
        let mut requester = MockRequester {
            requests: Vec::new(),
        };
        let now = Instant::now();

        reassembler.process_packet(
            GvspStatus::Success,
            header(1, ContentType::Leader, 0),
            &leader_bytes(false),
            &stream,
            &mut requester,
            now,
        );
        // Packet 1 withheld; packet 2 arrives, creating a gap at slot 1.
        reassembler.process_packet(
            GvspStatus::Success,
            header(1, ContentType::Payload, 2),
            b"BBBB",
            &stream,
            &mut requester,
            now,
        );

        let later = now + std::time::Duration::from_millis(5);
        reassembler.tick(&mut requester, later);

        assert_eq!(requester.requests.len(), 1);
        match requester.requests[0] {
            PacketResend::Standard {
                first_block,
                last_block,
                ..
            } => {
                assert_eq!(first_block, 1);
                assert_eq!(last_block, 1);
            }
            _ => panic!("expected standard resend"),
        }

        // A second tick before the packet_timeout elapses must not re-request.
        reassembler.tick(&mut requester, later + std::time::Duration::from_micros(1));
        assert_eq!(requester.requests.len(), 1);
    }

    #[test]
    fn exceeding_the_resend_ratio_stops_further_requests() {
        let cfg = StreamConfig {
            initial_packet_timeout: std::time::Duration::from_millis(0),
            packet_request_ratio: 0.0,
            ..StreamConfig::default()
        };
        let mut reassembler = Reassembler::new(cfg);
        let (_user, stream) = new_buffer_pool(2, 64);
        let mut requester = MockRequester {
            requests: Vec::new(),
        };
        let now = Instant::now();

        reassembler.process_packet(
            GvspStatus::Success,
            header(1, ContentType::Leader, 0),
            &leader_bytes(false),
            &stream,
            &mut requester,
            now,
        );
        reassembler.process_packet(
            GvspStatus::Success,
            header(1, ContentType::Payload, 2),
            b"BBBB",
            &stream,
            &mut requester,
            now,
        );
        reassembler.tick(&mut requester, now + std::time::Duration::from_millis(5));

        assert!(
            requester.requests.is_empty(),
            "ratio of 0 must suppress all resend requests"
        );
    }

    #[test]
    fn frame_with_only_a_leader_ages_out_as_timeout() {
        // Nothing beyond the leader ever arrived — the transfer never really started, so this
        // is a Timeout rather than a MissingPackets (a genuine mid-transfer loss).
        let cfg = StreamConfig {
            frame_retention: std::time::Duration::from_millis(10),
            ..StreamConfig::default()
        };
        let mut reassembler = Reassembler::new(cfg);
        let mut requester = MockRequester {
            requests: Vec::new(),
        };
        let now = Instant::now();
        let (_user, stream) = new_buffer_pool(2, 64);

        reassembler.process_packet(
            GvspStatus::Success,
            header(1, ContentType::Leader, 0),
            &leader_bytes(false),
            &stream,
            &mut requester,
            now,
        );

        let closed = reassembler.tick(&mut requester, now + std::time::Duration::from_millis(20));
        assert_eq!(closed.len(), 1);
        assert_eq!(
            closed[0].status,
            aravis_port_core::memory::BufferStatus::Timeout
        );
    }

    #[test]
    fn frame_missing_the_trailer_after_receiving_payload_ages_out_as_missing_packets() {
        let cfg = StreamConfig {
            frame_retention: std::time::Duration::from_millis(10),
            ..StreamConfig::default()
        };
        let mut reassembler = Reassembler::new(cfg);
        let mut requester = MockRequester {
            requests: Vec::new(),
        };
        let now = Instant::now();
        let (_user, stream) = new_buffer_pool(2, 64);

        reassembler.process_packet(
            GvspStatus::Success,
            header(1, ContentType::Leader, 0),
            &leader_bytes(false),
            &stream,
            &mut requester,
            now,
        );
        reassembler.process_packet(
            GvspStatus::Success,
            header(1, ContentType::Payload, 1),
            b"AAAA",
            &stream,
            &mut requester,
            now,
        );
        // Trailer never arrives.

        let closed = reassembler.tick(&mut requester, now + std::time::Duration::from_millis(20));
        assert_eq!(closed.len(), 1);
        assert_eq!(
            closed[0].status,
            aravis_port_core::memory::BufferStatus::MissingPackets
        );
    }

    fn ext_header(frame_id: u64, content_type: ContentType, packet_id: u32) -> GvspHeader {
        GvspHeader::Extended {
            flags: 0,
            content_type,
            frame_id,
            packet_id,
        }
    }

    /// A reassembler fed by hand, with a clock the test advances.
    struct Rig {
        reassembler: Reassembler,
        _user: aravis_port_core::memory::BufferPoolHandle,
        stream: BufferPoolStreamSide,
        requester: MockRequester,
        now: Instant,
    }

    impl Rig {
        fn new(buffers: usize) -> Self {
            // Packet sizes chosen so a payload packet carries exactly 4 bytes in either header
            // mode (20 IP + 8 UDP + 2 status + 6 or 18 header).
            let (user, stream) = new_buffer_pool(buffers, 64);
            Self {
                reassembler: Reassembler::new(StreamConfig {
                    packet_size: 40,
                    ..StreamConfig::default()
                }),
                _user: user,
                stream,
                requester: MockRequester {
                    requests: Vec::new(),
                },
                now: Instant::now(),
            }
        }

        fn send(&mut self, header: GvspHeader, payload: &[u8]) -> Vec<Buffer> {
            self.reassembler.process_packet(
                GvspStatus::Success,
                header,
                payload,
                &self.stream,
                &mut self.requester,
                self.now,
            )
        }

        /// Sends a whole frame (leader, payloads "AAAA" and "BBBB", trailer) and returns what
        /// closed.
        fn frame(
            &mut self,
            make: fn(u64, ContentType, u32) -> GvspHeader,
            frame_id: u64,
        ) -> Vec<Buffer> {
            let mut closed = self.send(make(frame_id, ContentType::Leader, 0), &leader_bytes(true));
            closed.extend(self.send(make(frame_id, ContentType::Payload, 1), b"AAAA"));
            closed.extend(self.send(make(frame_id, ContentType::Payload, 2), b"BBBB"));
            closed.extend(self.send(make(frame_id, ContentType::Trailer, 3), &trailer_bytes()));
            closed
        }

        /// Advances the clock past `frame_retention` and returns what aged out.
        fn age_out(&mut self) -> Vec<Buffer> {
            self.now += std::time::Duration::from_millis(150);
            self.reassembler.tick(&mut self.requester, self.now)
        }
    }

    fn ids_and_statuses(buffers: &[Buffer]) -> Vec<(u64, BufferStatus)> {
        buffers.iter().map(|b| (b.frame_id, b.status)).collect()
    }

    #[test]
    fn frame_id_distance_wraps_standard_ids_at_16_bits() {
        assert_eq!(frame_id_distance(5, 3, false), 2);
        assert_eq!(frame_id_distance(3, 5, false), -2);
        assert_eq!(frame_id_distance(0, 65535, false), 1);
        assert_eq!(frame_id_distance(1, 65535, false), 2);
        assert_eq!(frame_id_distance(65535, 1, false), -2);
        assert_eq!(frame_id_distance(70_000, 3, true), 69_997);
        assert_eq!(frame_id_distance(3, 70_000, true), -69_997);
        assert_eq!(frame_id_distance(0, u64::MAX, true), 1);
    }

    #[test]
    fn a_late_duplicate_of_a_closed_frame_is_discarded() {
        // rustcamserve#144: a resend answer or duplicate arriving after its frame completed
        // opened a second, leaderless frame under the same id, delivered as Timeout 100 ms later.
        let mut rig = Rig::new(2);
        assert_eq!(
            ids_and_statuses(&rig.frame(header, 1)),
            [(1, BufferStatus::Success)]
        );

        assert!(rig
            .send(header(1, ContentType::Payload, 1), b"AAAA")
            .is_empty());
        assert!(rig.age_out().is_empty(), "no second buffer for frame 1");
        // The duplicate took no buffer from the pool: the second one is still there.
        assert!(rig.stream.pop_input_buffer().is_some());
    }

    #[test]
    fn a_resend_answer_after_a_force_close_is_discarded() {
        let mut rig = Rig::new(4);
        // Frame 1 loses packet 1; two newer open frames force it closed as MissingPackets.
        rig.send(header(1, ContentType::Leader, 0), &leader_bytes(true));
        rig.send(header(1, ContentType::Payload, 2), b"BBBB");
        rig.send(header(1, ContentType::Trailer, 3), &trailer_bytes());
        rig.send(header(2, ContentType::Leader, 0), &leader_bytes(true));
        let closed = rig.send(header(3, ContentType::Leader, 0), &leader_bytes(true));
        assert_eq!(
            ids_and_statuses(&closed),
            [(1, BufferStatus::MissingPackets)]
        );

        // The answer to the resend of packet 1 arrives after the frame was given up.
        assert!(rig
            .send(header(1, ContentType::Payload, 1), b"AAAA")
            .is_empty());
        assert_eq!(
            ids_and_statuses(&rig.age_out()),
            [(2, BufferStatus::Timeout), (3, BufferStatus::Timeout)],
            "only frames 2 and 3 (just leaders) age out, frame 1 is not delivered again"
        );
    }

    #[test]
    fn a_never_seen_frame_behind_the_last_one_is_discarded() {
        let mut rig = Rig::new(4);
        rig.frame(header, 5);
        assert!(rig.frame(header, 3).is_empty());
        assert!(rig.age_out().is_empty());
    }

    #[test]
    fn a_duplicate_packet_does_not_rewrite_an_open_frame() {
        let mut rig = Rig::new(2);
        rig.send(header(1, ContentType::Leader, 0), &leader_bytes(true));
        rig.send(header(1, ContentType::Payload, 1), b"AAAA");
        rig.send(header(1, ContentType::Payload, 1), b"ZZ");
        rig.send(header(1, ContentType::Payload, 2), b"BBBB");
        let closed = rig.send(header(1, ContentType::Trailer, 3), &trailer_bytes());
        assert_eq!(ids_and_statuses(&closed), [(1, BufferStatus::Success)]);
        assert_eq!(closed[0].data(), b"AAAABBBB");
    }

    #[test]
    fn standard_frame_ids_continue_across_the_16_bit_wrap() {
        let mut rig = Rig::new(4);
        assert_eq!(
            ids_and_statuses(&rig.frame(header, 65535)),
            [(65535, BufferStatus::Success)]
        );
        assert_eq!(
            ids_and_statuses(&rig.frame(header, 1)),
            [(1, BufferStatus::Success)]
        );
        // A late duplicate of the frame before the wrap is still recognised as closed.
        assert!(rig
            .send(header(65535, ContentType::Payload, 1), b"AAAA")
            .is_empty());
        assert!(rig.age_out().is_empty());
    }

    #[test]
    fn an_id_far_behind_is_a_restart_of_the_frame_counter() {
        let mut rig = Rig::new(4);
        rig.frame(header, 500);
        assert_eq!(
            ids_and_statuses(&rig.frame(header, 1)),
            [(1, BufferStatus::Success)]
        );
        // And the restarted counter is now the reference: frame 2 starts normally.
        assert_eq!(
            ids_and_statuses(&rig.frame(header, 2)),
            [(2, BufferStatus::Success)]
        );
    }

    #[test]
    fn extended_ids_discard_late_frames_and_accept_restarts() {
        let mut rig = Rig::new(4);
        rig.reassembler.cfg.packet_size = 52;
        assert_eq!(
            ids_and_statuses(&rig.frame(ext_header, 1_000_000)),
            [(1_000_000, BufferStatus::Success)]
        );
        assert!(rig.frame(ext_header, 999_950).is_empty());
        assert!(rig.age_out().is_empty());
        assert_eq!(
            ids_and_statuses(&rig.frame(ext_header, 1)),
            [(1, BufferStatus::Success)]
        );
    }

    #[test]
    fn statistics_count_outcomes_discards_and_underruns() {
        let mut rig = Rig::new(2);
        rig.frame(header, 1);
        rig.send(header(1, ContentType::Payload, 1), b"AAAA"); // late: frame 1 is closed
        rig.send(header(2, ContentType::Leader, 0), &leader_bytes(true));
        rig.send(header(2, ContentType::Payload, 1), b"AAAA");
        rig.send(header(2, ContentType::Payload, 1), b"AAAA"); // duplicate
        rig.send(header(3, ContentType::Leader, 0), &leader_bytes(true)); // no buffer left
        rig.age_out(); // frame 2 closes as MissingPackets

        assert_eq!(
            rig.reassembler.statistics(),
            StreamStatistics {
                frames_completed: 1,
                frames_missing_packets: 1,
                packets_received: 9,
                packets_late: 1,
                packets_duplicate: 1,
                packets_without_buffer: 1,
                ..StreamStatistics::default()
            }
        );
    }

    #[test]
    fn statistics_count_resends_error_packets_and_leaderless_frames() {
        let mut rig = Rig::new(4);
        rig.reassembler.cfg.initial_packet_timeout = std::time::Duration::ZERO;
        rig.send(header(1, ContentType::Leader, 0), &leader_bytes(true));
        rig.send(header(1, ContentType::Payload, 2), b"BBBB");
        rig.now += std::time::Duration::from_millis(1);
        rig.send(header(1, ContentType::Trailer, 3), &trailer_bytes()); // requests packet 1
        let closed = rig.send(header(1, ContentType::Payload, 1), b"AAAA");
        assert_eq!(ids_and_statuses(&closed), [(1, BufferStatus::Success)]);

        rig.send(header(2, ContentType::Payload, 1), b"AAAA"); // starts without its leader
        rig.reassembler.process_packet(
            GvspStatus::Error(0x800c),
            header(2, ContentType::Payload, 2),
            &[],
            &rig.stream,
            &mut rig.requester,
            rig.now,
        );
        rig.age_out(); // frame 2 never got its leader: Timeout

        let stats = rig.reassembler.statistics();
        assert_eq!(
            stats,
            StreamStatistics {
                frames_completed: 1,
                frames_timeout: 1,
                frames_without_leader: 1,
                packets_received: 6,
                packets_error: 1,
                packets_resent: 1,
                // Frame 1's packet 1 only: frame 2's error packet stops its resends before its
                // leader is overdue.
                resend_requests: 1,
                resend_packets_requested: 1,
                ..StreamStatistics::default()
            }
        );
        assert_eq!(stats.frames_delivered(), 2);
        assert_eq!(stats.frames_failed(), 1);
    }

    #[test]
    fn a_gap_before_the_trailer_is_requested_while_newer_frames_arrive() {
        // rustcamserve#148: packet 2 of frame 1 is lost, the trailer follows before the gap is
        // overdue, and from then on only frame 2's packets arrive. The gap must still be
        // requested once overdue, not wait out frame_retention as MissingPackets.
        let mut rig = Rig::new(4);
        rig.send(header(1, ContentType::Leader, 0), &leader_bytes(true));
        rig.send(header(1, ContentType::Payload, 1), b"AAAA");
        rig.send(header(1, ContentType::Payload, 3), b"CCCC");
        rig.send(header(1, ContentType::Trailer, 4), &trailer_bytes());
        assert!(rig.requester.requests.is_empty(), "not overdue yet");

        rig.now += std::time::Duration::from_millis(2);
        rig.send(header(2, ContentType::Leader, 0), &leader_bytes(true));
        assert!(
            matches!(
                rig.requester.requests.as_slice(),
                [PacketResend::Standard {
                    frame_id: 1,
                    first_block: 2,
                    last_block: 2
                }]
            ),
            "{:?}",
            rig.requester.requests
        );

        // The resend answer completes frame 1.
        let closed = rig.send(header(1, ContentType::Payload, 2), b"BBBB");
        assert_eq!(ids_and_statuses(&closed), [(1, BufferStatus::Success)]);
        assert_eq!(closed[0].data(), b"AAAABBBBCCCC");
    }
}
