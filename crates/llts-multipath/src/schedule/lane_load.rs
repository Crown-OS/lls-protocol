use crate::lane::LaneEstimator;
use crate::wire::LaneId;

/// One lane's outstanding work, as the admission rule sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LaneLoad {
    pub lane: LaneId,
    /// Bulk bytes assigned to the lane and not yet acknowledged.
    pub queued_bytes: u64,
    /// Bytes of more urgent traffic waiting on the lane, which go out first.
    pub ahead_bytes: u64,
    pub estimator: LaneEstimator,
}

impl LaneLoad {
    /// Microseconds until this lane would finish `len` more bytes and the acknowledgement could
    /// be back: the queue drains, the bytes cross, and half a round trip passes.
    pub const fn completion_micros(&self, len: u64) -> u64 {
        let pending = self
            .queued_bytes
            .saturating_add(self.ahead_bytes)
            .saturating_add(len);
        self.estimator.drain_micros(pending) + self.estimator.rtt_micros() as u64 / 2
    }
}
