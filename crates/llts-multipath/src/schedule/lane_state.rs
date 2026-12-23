use crate::lane::LaneEstimator;
use crate::medium::{LaneProfile, RadioGroup};
use crate::schedule::LaneLoad;
use crate::schedule::delivery_counter::DeliveryCounter;
use crate::util::rate::bytes_in;
use crate::wire::LaneId;

/// What one object's scheduler knows about one lane.
#[derive(Debug)]
pub(super) struct LaneState {
    pub(super) radio_group: RadioGroup,
    pub(super) estimator: LaneEstimator,
    /// Bytes of this object assigned to the lane and not yet acknowledged.
    pub(super) queued_bytes: u64,
    /// Bytes of more urgent traffic waiting on the lane.
    pub(super) ahead_bytes: u64,
    /// Bytes of other objects assigned to the lane and not yet acknowledged. The lane sends
    /// them too, so they count against its in-flight limit and its completion time.
    pub(super) other_bulk_bytes: u64,
    pub(super) inflight_chunks: u32,
    pub(super) delivery: DeliveryCounter,
    pub(super) delivered_bytes: u64,
    pub(super) delivered_chunks: u32,
    pub(super) duplicate_wins: u32,
    pub(super) stalls: u32,
    /// Missed a deadline, and nothing has arrived from it since (CMT-PF, Natarajan et al. 2009).
    pub(super) suspect: bool,
    /// The session's view: the lane answers its pings.
    pub(super) available: bool,
    /// Stopped by the probe for a measurement.
    pub(super) suspended: bool,
    /// Stopped by the probe because the object went faster without it.
    pub(super) parked: bool,
}

impl LaneState {
    pub(super) const fn new(profile: &LaneProfile) -> Self {
        Self {
            radio_group: profile.radio_group,
            estimator: LaneEstimator::from_profile(profile),
            queued_bytes: 0,
            ahead_bytes: 0,
            other_bulk_bytes: 0,
            inflight_chunks: 0,
            delivery: DeliveryCounter::NONE,
            delivered_bytes: 0,
            delivered_chunks: 0,
            duplicate_wins: 0,
            stalls: 0,
            suspect: false,
            available: true,
            suspended: false,
            parked: false,
        }
    }

    /// The one rule for whether a lane may get new work, apart from room and rank. Every
    /// decision in the scheduler uses it.
    pub(super) const fn takes_work(&self) -> bool {
        self.available && !self.suspect && !self.suspended && !self.parked
    }

    pub(super) const fn load(&self, lane: LaneId) -> LaneLoad {
        LaneLoad {
            lane,
            queued_bytes: self.queued_bytes,
            ahead_bytes: self.ahead_bytes.saturating_add(self.other_bulk_bytes),
            estimator: self.estimator,
        }
    }

    /// Whether the lane has room for one more chunk of `chunk_len` from this object.
    ///
    /// Each object may keep one chunk on the lane, so an object with large chunks cannot shut
    /// out one with small chunks. Past that, every object's bytes on the lane together stay
    /// under what the lane sends in the queue target and a round trip, or under this object's
    /// own in-flight limit if that is larger: a lane slower than one chunk per window still
    /// gets two chunks of each object, so it does not idle while an acknowledgement travels.
    pub(super) fn has_room(&self, chunk_len: u32, queue_target_micros: u64, ceiling: u32) -> bool {
        if self.inflight_chunks == 0 {
            return true;
        }
        let limit = self.inflight_limit(chunk_len, queue_target_micros, ceiling);
        let own_limit_bytes = u64::from(limit) * u64::from(chunk_len);
        let lane_budget = if self.estimator.is_measured() {
            bytes_in(
                self.estimator.bandwidth_kbps(),
                self.window_micros(queue_target_micros),
            )
            .max(own_limit_bytes)
        } else {
            own_limit_bytes
        };
        let lane_bytes = self.queued_bytes.saturating_add(self.other_bulk_bytes);
        self.inflight_chunks < limit && lane_bytes < lane_budget
    }

    fn window_micros(&self, queue_target_micros: u64) -> u64 {
        queue_target_micros.saturating_add(u64::from(self.estimator.rtt_micros()))
    }

    /// How many chunks this lane may hold at once.
    ///
    /// Enough to cover what the lane sends in `queue_target_micros` plus a round trip, so it
    /// never idles waiting for an acknowledgement, and never less than two once measured, for
    /// the same reason. An unmeasured lane holds one: queueing on a wrong hint is what stalls.
    pub(super) fn inflight_limit(
        &self,
        chunk_len: u32,
        queue_target_micros: u64,
        ceiling: u32,
    ) -> u32 {
        if !self.estimator.is_measured() {
            return 1;
        }
        let bytes = bytes_in(
            self.estimator.bandwidth_kbps(),
            self.window_micros(queue_target_micros),
        );
        let earned = u32::try_from(bytes.div_ceil(u64::from(chunk_len.max(1)))).unwrap_or(u32::MAX);
        earned.clamp(2, ceiling.max(2))
    }
}
