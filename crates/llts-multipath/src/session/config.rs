use crate::crypto::{Role, SessionSecret};
use crate::schedule::ChunkScheduler;

/// Knobs the platform sets, mostly from how much power it will spend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tuning {
    pub max_inflight_per_lane: u32,
    /// Lanes that may carry bulk at once. On battery one good lane is usually cheaper in energy
    /// than several (eMPTCP, Lim et al. 2015).
    pub max_bulk_lanes: usize,
    /// Measure each lane's contribution and park a lane that slows the object down.
    pub probing: bool,
    pub ping_interval_micros: u64,
    /// How long a receiver holds an acknowledgement to batch it with the next ones.
    pub ack_delay_micros: u64,
    pub ack_batch: usize,
    /// How much sending time one bulk slice may take on its lane. Urgent frames wait behind at
    /// most one slice, so this bounds the latency bulk adds to input and control.
    pub slice_target_micros: u64,
    /// The receive credit for each incoming object: bytes the sender may have sent and not yet
    /// had acknowledged. Verified chunks wait in memory until storage reports them written, so
    /// this bounds that memory, for each object this end accepts.
    pub receive_window_bytes: u64,
}

impl Tuning {
    /// Plugged in, or a USB cable that charges the phone: use every lane.
    pub const UNCONSTRAINED: Self = Self {
        max_inflight_per_lane: ChunkScheduler::DEFAULT_MAX_INFLIGHT_PER_LANE,
        max_bulk_lanes: 8,
        probing: true,
        ping_interval_micros: 1_000_000,
        ack_delay_micros: 2_000,
        ack_batch: 32,
        slice_target_micros: 1_000,
        receive_window_bytes: 32 * 1024 * 1024,
    };

    pub const ON_BATTERY: Self = Self {
        max_bulk_lanes: 1,
        probing: false,
        ping_interval_micros: 5_000_000,
        ..Self::UNCONSTRAINED
    };
}

impl Default for Tuning {
    fn default() -> Self {
        Self::UNCONSTRAINED
    }
}

/// What a session needs to start.
#[derive(Debug, Clone)]
pub struct SessionConfig {
    pub role: Role,
    pub secret: SessionSecret,
    pub tuning: Tuning,
}
