use crate::medium::LaneProfile;
use crate::util::rate::{drain_micros, kbps_of};

/// A smoothed view of what one lane actually delivers.
///
/// Weighted a quarter per sample, so one slow chunk does not evict a lane but a sustained
/// collapse moves the estimate within a few chunks. Integer arithmetic throughout: this runs on
/// every assignment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LaneEstimator {
    bandwidth_kbps: u32,
    rtt_micros: u32,
    measured: bool,
}

impl LaneEstimator {
    const SMOOTHING_DIVISOR: u64 = 4;

    pub const fn from_profile(profile: &LaneProfile) -> Self {
        Self {
            bandwidth_kbps: profile.bandwidth_hint_kbps,
            rtt_micros: profile.rtt_hint_micros,
            measured: false,
        }
    }

    /// Records `bytes` delivered in `elapsed_micros` of sending. The first measurement replaces
    /// the profile's hint outright.
    pub fn observe_delivery(&mut self, bytes: u64, elapsed_micros: u64) {
        let Some(sample) = kbps_of(bytes, elapsed_micros) else {
            return;
        };
        self.bandwidth_kbps = if self.measured {
            smooth(u64::from(self.bandwidth_kbps), u64::from(sample))
        } else {
            sample
        }
        .max(1);
        self.measured = true;
    }

    /// Lowers the estimate to what the lane provably did not beat: `bytes` were still not
    /// delivered after `elapsed_micros`.
    pub fn cap_delivery(&mut self, bytes: u64, elapsed_micros: u64) {
        if let Some(ceiling) = kbps_of(bytes, elapsed_micros) {
            self.bandwidth_kbps = self.bandwidth_kbps.min(ceiling).max(1);
        }
    }

    /// Takes a rate another estimator measured, such as the chunk scheduler's for bulk.
    pub const fn set_bandwidth(&mut self, kbps: u32) {
        self.bandwidth_kbps = if kbps == 0 { 1 } else { kbps };
        self.measured = true;
    }

    pub fn observe_rtt(&mut self, micros: u32) {
        self.rtt_micros = smooth(u64::from(self.rtt_micros), u64::from(micros));
    }

    pub const fn bandwidth_kbps(&self) -> u32 {
        self.bandwidth_kbps
    }

    pub const fn rtt_micros(&self) -> u32 {
        self.rtt_micros
    }

    pub const fn is_measured(&self) -> bool {
        self.measured
    }

    pub const fn drain_micros(&self, bytes: u64) -> u64 {
        drain_micros(bytes, self.bandwidth_kbps)
    }
}

fn smooth(previous: u64, sample: u64) -> u32 {
    let divisor = LaneEstimator::SMOOTHING_DIVISOR;
    let blended = (sample + previous.saturating_mul(divisor - 1)) / divisor;
    u32::try_from(blended).unwrap_or(u32::MAX)
}
