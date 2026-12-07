use crate::medium::LaneProfile;
use crate::util::rate::drain_micros;
use crate::wire::LaneId;

/// What the router knows about one lane when it chooses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LaneView {
    pub lane: LaneId,
    pub profile: LaneProfile,
    pub rtt_micros: u32,
    pub bandwidth_kbps: u32,
    /// Bytes already queued on the lane that would go out before this traffic.
    pub backlog_bytes: u64,
    /// The lane missed a deadline and nothing has arrived on it since.
    pub suspect: bool,
}

impl LaneView {
    /// When `len` more bytes would reach the peer: the queue ahead drains, these bytes cross,
    /// and then half a round trip.
    ///
    /// Counting the queue is what makes this shortest-transmission-time-first rather than
    /// lowest-RTT-first: a USB lane with a full queue loses a message to an idle Wi-Fi lane.
    pub const fn delivery_micros(&self, len: usize) -> u64 {
        drain_micros(
            self.backlog_bytes.saturating_add(len as u64),
            self.bandwidth_kbps,
        ) + self.rtt_micros as u64 / 2
    }

    pub const fn fits(&self, frame_len: usize) -> bool {
        frame_len <= self.profile.max_frame_len
    }
}
