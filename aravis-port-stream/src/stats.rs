use std::sync::atomic::{AtomicU64, Ordering};

/// Cumulative counters of one GVSP stream since it started: a snapshot taken by
/// [`StreamHandle::statistics`](crate::StreamHandle::statistics).
///
/// They tell loss on the network from loss in the receiver. Packets the network or the device
/// lost show up as resend requests, and as `frames_missing_packets` when a resend didn't arrive
/// in time. Packets that reached the receiver but were not used show up as `packets_late`,
/// `packets_duplicate`, `packets_without_buffer` and `packets_malformed`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StreamStatistics {
    /// Frames delivered complete ([`BufferStatus::Success`]).
    ///
    /// [`BufferStatus::Success`]: aravis_port_core::memory::BufferStatus::Success
    pub frames_completed: u64,
    /// Frames delivered as `Timeout`: nothing contiguous from their start arrived before
    /// `frame_retention` expired.
    pub frames_timeout: u64,
    /// Frames delivered as `MissingPackets`: some packets never arrived, resends included.
    pub frames_missing_packets: u64,
    /// Frames delivered as `SizeMismatch`: their data couldn't be laid out in the buffer.
    pub frames_size_mismatch: u64,
    /// Frames whose first packet seen was not their leader (the leader was lost or reordered,
    /// or the frame only got a buffer partway through).
    pub frames_without_leader: u64,
    /// GVSP packets received, whatever happened to them afterwards (malformed ones excluded).
    pub packets_received: u64,
    /// Packets discarded because their frame was already closed or too late to start (a
    /// duplicate, or a resend answer that came after its frame was delivered).
    pub packets_late: u64,
    /// Packets of an open frame that had already been received.
    pub packets_duplicate: u64,
    /// Packets with an error status, typically a resend answered with "packet unavailable".
    pub packets_error: u64,
    /// Packets dropped because no free buffer was available to start their frame (the consumer
    /// holds every buffer of the pool).
    pub packets_without_buffer: u64,
    /// Datagrams whose GVSP header couldn't be parsed.
    pub packets_malformed: u64,
    /// Packets that filled a slot a resend had been requested for.
    pub packets_resent: u64,
    /// Resend requests (`PACKETRESEND_CMD`) sent.
    pub resend_requests: u64,
    /// Packets asked for by those requests.
    pub resend_packets_requested: u64,
}

/// The live counters behind [`StreamStatistics`], shared between the receiver thread, which
/// increments them, and the stream handle, which reads them. Relaxed ordering: each counter is
/// independent, and a snapshot taken while the stream runs is only approximately consistent
/// across counters.
#[derive(Debug, Default)]
pub(crate) struct StatsCounters {
    pub(crate) frames_completed: AtomicU64,
    pub(crate) frames_timeout: AtomicU64,
    pub(crate) frames_missing_packets: AtomicU64,
    pub(crate) frames_size_mismatch: AtomicU64,
    pub(crate) frames_without_leader: AtomicU64,
    pub(crate) packets_received: AtomicU64,
    pub(crate) packets_late: AtomicU64,
    pub(crate) packets_duplicate: AtomicU64,
    pub(crate) packets_error: AtomicU64,
    pub(crate) packets_without_buffer: AtomicU64,
    pub(crate) packets_malformed: AtomicU64,
    pub(crate) packets_resent: AtomicU64,
    pub(crate) resend_requests: AtomicU64,
    pub(crate) resend_packets_requested: AtomicU64,
}

pub(crate) fn bump(counter: &AtomicU64) {
    add(counter, 1);
}

pub(crate) fn add(counter: &AtomicU64, n: u64) {
    counter.fetch_add(n, Ordering::Relaxed);
}

impl StatsCounters {
    pub(crate) fn snapshot(&self) -> StreamStatistics {
        let get = |c: &AtomicU64| c.load(Ordering::Relaxed);
        StreamStatistics {
            frames_completed: get(&self.frames_completed),
            frames_timeout: get(&self.frames_timeout),
            frames_missing_packets: get(&self.frames_missing_packets),
            frames_size_mismatch: get(&self.frames_size_mismatch),
            frames_without_leader: get(&self.frames_without_leader),
            packets_received: get(&self.packets_received),
            packets_late: get(&self.packets_late),
            packets_duplicate: get(&self.packets_duplicate),
            packets_error: get(&self.packets_error),
            packets_without_buffer: get(&self.packets_without_buffer),
            packets_malformed: get(&self.packets_malformed),
            packets_resent: get(&self.packets_resent),
            resend_requests: get(&self.resend_requests),
            resend_packets_requested: get(&self.resend_packets_requested),
        }
    }
}

impl StreamStatistics {
    /// Frames delivered in any state.
    pub fn frames_delivered(&self) -> u64 {
        self.frames_completed + self.frames_failed()
    }

    /// Frames delivered incomplete (`Timeout`, `MissingPackets` or `SizeMismatch`).
    pub fn frames_failed(&self) -> u64 {
        self.frames_timeout + self.frames_missing_packets + self.frames_size_mismatch
    }
}
