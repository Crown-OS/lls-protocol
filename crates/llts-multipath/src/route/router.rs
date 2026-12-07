use crate::medium::Delivery;
use crate::route::{ClassRate, LaneView, TrafficClass};
use crate::wire::LaneId;

/// The lanes one packet goes out on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    One(LaneId),
    /// The same packet on two lanes; llts drops whichever copy arrives second.
    Two(LaneId, LaneId),
}

#[derive(Debug, Clone, Copy)]
struct Pin {
    lane: LaneId,
    challenger: Option<(LaneId, u64)>,
}

/// Chooses lanes for llts packets, per traffic class.
///
/// - Control and data take the lane that would deliver them first, counting what is already
///   queued there.
/// - Input does the same, and also sends a copy on the next lane when the best one can lose
///   packets or is suspect: a lost keypress costs more than a few duplicate bytes.
/// - Audio and video stay on one lane. Striping a stream across lanes with different delays
///   reorders its packets, and the jitter buffer would turn that into latency. The router moves
///   the stream only when another lane has been clearly better for a while, or the lane is gone.
#[derive(Debug, Default)]
pub struct Router {
    pins: [Option<Pin>; 2],
    rates: [ClassRate; TrafficClass::COUNT],
}

impl Router {
    /// How long a better lane must stay better before a stream moves to it.
    pub const SWITCH_DWELL_MICROS: u64 = 300_000;
    /// A challenger must beat the pinned lane by a quarter, plus this, to count as better.
    const SWITCH_MARGIN_MICROS: u64 = 1_000;
    /// The second copy of input goes out only if it would arrive within this of the first.
    const REDUNDANCY_WINDOW_MICROS: u64 = 25_000;

    pub fn route(
        &mut self,
        class: TrafficClass,
        frame_len: usize,
        lanes: &[LaneView],
        now_micros: u64,
    ) -> Option<Route> {
        if let Some(rate) = self.rates.get_mut(class.index()) {
            rate.record(frame_len, now_micros);
        }
        let candidates: Vec<LaneView> = lanes
            .iter()
            .filter(|view| view.fits(frame_len) && view.profile.carries_control())
            .copied()
            .collect();
        match class {
            TrafficClass::Control | TrafficClass::Data | TrafficClass::Bulk => {
                fastest(&candidates, frame_len).map(|view| Route::One(view.lane))
            }
            TrafficClass::Input => redundant(&candidates, frame_len),
            TrafficClass::Audio | TrafficClass::Video => {
                let demand_kbps = self.rate_of(class).kbps();
                self.pinned(class, &candidates, frame_len, demand_kbps, now_micros)
                    .map(Route::One)
            }
        }
    }

    /// The lane a stream is pinned to, if any.
    pub fn pinned_lane(&self, class: TrafficClass) -> Option<LaneId> {
        pin_slot(class)
            .and_then(|slot| self.pins.get(slot))
            .and_then(|pin| pin.map(|pin| pin.lane))
    }

    fn rate_of(&self, class: TrafficClass) -> ClassRate {
        self.rates.get(class.index()).copied().unwrap_or_default()
    }

    fn pinned(
        &mut self,
        class: TrafficClass,
        candidates: &[LaneView],
        frame_len: usize,
        demand_kbps: u32,
        now_micros: u64,
    ) -> Option<LaneId> {
        let able: Vec<LaneView> = candidates
            .iter()
            .filter(|view| u64::from(view.bandwidth_kbps) * 4 >= u64::from(demand_kbps) * 5)
            .copied()
            .collect();
        let pool = if able.is_empty() { candidates } else { &able };
        let best = fastest(pool, frame_len)?;
        let slot = self.pins.get_mut(pin_slot(class)?)?;

        let current = slot.and_then(|pin| {
            pool.iter()
                .find(|view| view.lane == pin.lane && !view.suspect)
                .map(|view| (pin, *view))
        });
        let Some((mut pin, current_view)) = current else {
            *slot = Some(Pin {
                lane: best.lane,
                challenger: None,
            });
            return Some(best.lane);
        };

        let best_micros = best.delivery_micros(frame_len);
        let current_micros = current_view.delivery_micros(frame_len);
        let clearly_better = best.lane != pin.lane
            && best_micros.saturating_mul(5) / 4 + Self::SWITCH_MARGIN_MICROS < current_micros;
        pin.challenger = match (clearly_better, pin.challenger) {
            (false, _) => None,
            (true, Some((lane, since))) if lane == best.lane => Some((lane, since)),
            (true, _) => Some((best.lane, now_micros)),
        };
        if let Some((lane, since)) = pin.challenger
            && now_micros.saturating_sub(since) >= Self::SWITCH_DWELL_MICROS
        {
            pin = Pin {
                lane,
                challenger: None,
            };
        }
        *slot = Some(pin);
        Some(pin.lane)
    }
}

const fn pin_slot(class: TrafficClass) -> Option<usize> {
    match class {
        TrafficClass::Audio => Some(0),
        TrafficClass::Video => Some(1),
        _ => None,
    }
}

/// Shortest transmission time first, preferring lanes that are not suspect.
fn fastest(candidates: &[LaneView], frame_len: usize) -> Option<LaneView> {
    let healthy = candidates
        .iter()
        .filter(|view| !view.suspect)
        .min_by_key(|view| (view.delivery_micros(frame_len), view.lane));
    healthy
        .or_else(|| {
            candidates
                .iter()
                .min_by_key(|view| (view.delivery_micros(frame_len), view.lane))
        })
        .copied()
}

fn redundant(candidates: &[LaneView], frame_len: usize) -> Option<Route> {
    let best = fastest(candidates, frame_len)?;
    let best_can_lose = best.profile.delivery == Delivery::Datagram || best.suspect;
    if !best_can_lose {
        return Some(Route::One(best.lane));
    }
    let deadline = best
        .delivery_micros(frame_len)
        .saturating_add(Router::REDUNDANCY_WINDOW_MICROS);
    let second = candidates
        .iter()
        .filter(|view| view.lane != best.lane && view.delivery_micros(frame_len) <= deadline)
        .min_by_key(|view| (view.delivery_micros(frame_len), view.lane));
    Some(match second {
        Some(second) => Route::Two(best.lane, second.lane),
        None => Route::One(best.lane),
    })
}
