use llts_core::congestion::NetworkUsage;
use llts_core::link::LinkKind;
use llts_core::session::PathMetrics;
use llts_multipath::medium::Medium;
use llts_multipath::session::MultipathSession;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Pressure {
    Idle,
    Clear,
    Congested,
}

impl Pressure {
    pub(super) fn sample(metrics: Option<PathMetrics>) -> Self {
        let Some(path) = metrics.filter(|p| p.link == LinkKind::Wifi) else {
            return Self::Idle;
        };
        if path.sent_bitrate.is_none() && path.queued_bytes == 0 {
            Self::Idle
        } else if path.usage == NetworkUsage::Overusing
            || path.queue_delay >= Duration::from_millis(10)
            || path.queue_estimate_millis >= 10.0
        {
            Self::Congested
        } else {
            Self::Clear
        }
    }
}

#[derive(Default)]
pub(super) struct Radio {
    pub limit: Option<u32>,
    recovery_target: u32,
    sample: Option<(Instant, u64)>,
}

impl Radio {
    pub(super) fn apply(&mut self, session: &mut MultipathSession, pressure: Pressure) {
        let previous = self.limit;
        let mut sent = 0_u64;
        let mut estimate = 0;
        if pressure == Pressure::Idle {
            self.sample = None;
        } else {
            for lane in session
                .lane_reports()
                .iter()
                .filter(|lane| matches!(lane.medium, Medium::WifiInfra | Medium::WifiDirect))
            {
                sent = sent.saturating_add(lane.bytes_sent);
                estimate = estimate.max(lane.bandwidth_kbps);
            }
        }
        let measured = if pressure == Pressure::Idle {
            0
        } else {
            self.sent_rate(Instant::now(), sent, estimate)
        };
        self.update(pressure, measured);
        if self.limit != previous {
            session.set_wifi_bulk_limit(self.limit);
        }
    }

    fn sent_rate(&mut self, now: Instant, sent: u64, estimate: u32) -> u32 {
        let Some((last, bytes)) = self.sample.replace((now, sent)) else {
            return estimate.min(16_384);
        };
        let millis = now.duration_since(last).as_millis().max(1);
        let kbps = u128::from(sent.saturating_sub(bytes)) * 8 / millis;
        u32::try_from(kbps).unwrap_or(u32::MAX).min(estimate)
    }

    fn update(&mut self, pressure: Pressure, measured: u32) {
        self.limit = match pressure {
            Pressure::Idle => None,
            Pressure::Congested => {
                if self.limit.is_none() {
                    self.recovery_target = measured.max(4096);
                }
                Some((self.limit.unwrap_or(measured) / 2).max(1024))
            }
            Pressure::Clear => self.limit.and_then(|limit| {
                let raised = limit.saturating_add((self.recovery_target / 20).max(512));
                (raised < self.recovery_target).then_some(raised)
            }),
        };
    }
}

#[test]
fn bulk_uses_spare_capacity_then_backs_off_and_recovers_gradually() {
    let mut radio = Radio::default();
    use llts_core::units::{Bitrate, LossRate};
    let mut path = PathMetrics {
        path: Default::default(),
        active: true,
        link: LinkKind::Wifi,
        target_bitrate: Bitrate::HIGH,
        pacing_rate: Bitrate::HIGH,
        sent_bitrate: Bitrate::from_kilobits_per_second(8_000),
        queued_bytes: 0,
        queue_delay: Duration::ZERO,
        round_trip: Duration::from_millis(4),
        loss_rate: LossRate::NONE,
        usage: NetworkUsage::Normal,
        queue_estimate_millis: 1.0,
    };
    let now = Instant::now();
    radio.sent_rate(now, 0, 400_000);
    let spare = radio.sent_rate(now + Duration::from_millis(100), 1_150_000, 400_000);
    assert_eq!(spare, 100_000 - 8_000);
    radio.update(Pressure::sample(Some(path)), spare);
    assert_eq!(radio.limit, None);
    path.usage = NetworkUsage::Overusing;
    radio.update(Pressure::sample(Some(path)), spare);
    assert_eq!(radio.limit, Some(46_000));
    radio.update(Pressure::Congested, spare);
    assert_eq!(radio.limit, Some(23_000));
    radio.update(Pressure::Clear, spare);
    assert_eq!(radio.limit, Some(27_600));
    for _ in 0..20 {
        radio.update(Pressure::Clear, spare);
    }
    assert_eq!(radio.limit, None);
}
