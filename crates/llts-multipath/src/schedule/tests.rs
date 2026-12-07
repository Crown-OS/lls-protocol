#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::cast_possible_truncation,
    reason = "a test that indexes out of bounds should fail loudly, not return an error"
)]

use std::collections::VecDeque;

use super::{ChunkScheduler, MarginalContributionProbe, ProbeAction};
use crate::medium::LaneProfile;
use crate::object::ChunkLayout;
use crate::wire::LaneId;

/// A lane in the simulation: sends its queue one chunk at a time at `kbps`, then the
/// acknowledgement takes `rtt_micros / 2` to come back.
struct SimLane {
    id: LaneId,
    profile: LaneProfile,
    kbps: u64,
    rtt_micros: u64,
    queue: VecDeque<(u32, u32)>,
    busy_until: u64,
    acks: Vec<(u64, u32)>,
    alive: bool,
}

impl SimLane {
    fn new(id: u16, profile: LaneProfile, kbps: u64, rtt_micros: u64) -> Self {
        Self {
            id: LaneId::new(id),
            profile,
            kbps,
            rtt_micros,
            queue: VecDeque::new(),
            busy_until: 0,
            acks: Vec::new(),
            alive: true,
        }
    }
}

struct Outcome {
    finished_at: u64,
    delivered_by: Vec<u64>,
}

fn run(layout: ChunkLayout, lanes: &mut [SimLane], step_micros: u64) -> Outcome {
    let mut scheduler = ChunkScheduler::new(layout);
    for lane in lanes.iter() {
        scheduler.add_lane(lane.id, &lane.profile);
    }
    let mut now = 0;
    while !scheduler.is_complete() {
        assert!(now < 600_000_000, "the simulation did not finish");
        for lane in lanes.iter_mut() {
            while let Some(assignment) = scheduler.next_assignment(lane.id, now) {
                lane.queue.push_back((assignment.index, assignment.len));
            }
            if lane.alive
                && lane.busy_until <= now
                && let Some((index, len)) = lane.queue.pop_front()
            {
                let sending = u64::from(len) * 8_000 / lane.kbps;
                lane.busy_until = now + sending;
                lane.acks
                    .push((lane.busy_until + lane.rtt_micros / 2, index));
            }
            let (due, later): (Vec<_>, Vec<_>) =
                lane.acks.drain(..).partition(|(at, _)| *at <= now);
            lane.acks = later;
            for (_, index) in due {
                scheduler.on_delivered(index, lane.id, now);
            }
        }
        for (index, lane) in scheduler.detect_stalls(now) {
            if let Some(sim) = lanes.iter_mut().find(|sim| sim.id == lane) {
                sim.queue.retain(|(queued, _)| *queued != index);
            }
        }
        now += step_micros;
    }
    let delivered_by = lanes
        .iter()
        .map(|lane| {
            scheduler
                .lane_stats()
                .find(|stats| stats.lane == lane.id)
                .map_or(0, |stats| stats.delivered_bytes)
        })
        .collect();
    Outcome {
        finished_at: now,
        delivered_by,
    }
}

const MIB: u64 = 1 << 20;

#[test]
fn one_lane_carries_everything() {
    let layout = ChunkLayout::for_len(8 * MIB).unwrap();
    let mut lanes = [SimLane::new(1, LaneProfile::USB_ACCESSORY, 280_000, 500)];
    let outcome = run(layout, &mut lanes, 1_000);
    assert_eq!(outcome.delivered_by, vec![8 * MIB]);
}

#[test]
fn a_slow_lane_helps_but_never_holds_up_the_tail() {
    let layout = ChunkLayout::for_len(64 * MIB).unwrap();
    let mut alone = [SimLane::new(1, LaneProfile::WIFI_STREAM, 200_000, 4_000)];
    let fast_alone = run(layout, &mut alone, 1_000).finished_at;

    let mut lanes = [
        SimLane::new(1, LaneProfile::WIFI_STREAM, 200_000, 4_000),
        SimLane::new(2, LaneProfile::USB_ACCESSORY, 280_000, 500),
        SimLane::new(3, LaneProfile::BLUETOOTH_RFCOMM, 1_600, 30_000),
    ];
    let outcome = run(layout, &mut lanes, 1_000);
    assert!(
        outcome.finished_at * 100 < fast_alone * 50,
        "three lanes took {} µs, Wi-Fi alone {fast_alone} µs",
        outcome.finished_at
    );
    let ideal = 64 * MIB * 8_000 / (200_000 + 280_000 + 1_600);
    assert!(
        outcome.finished_at < ideal * 115 / 100,
        "took {} µs against an ideal of {ideal} µs",
        outcome.finished_at
    );
}

#[test]
fn a_dead_lane_hands_its_chunks_to_the_others() {
    let layout = ChunkLayout::for_len(16 * MIB).unwrap();
    let mut lanes = [
        SimLane::new(1, LaneProfile::USB_ACCESSORY, 280_000, 500),
        SimLane::new(2, LaneProfile::WIFI_STREAM, 200_000, 4_000),
    ];
    lanes[0].alive = false;
    let outcome = run(layout, &mut lanes, 1_000);
    assert_eq!(outcome.delivered_by[1], 16 * MIB);
}

#[test]
fn a_stalled_lane_is_suspect_and_its_chunk_goes_first() {
    let layout = ChunkLayout::for_len(16 * MIB).unwrap();
    let mut scheduler = ChunkScheduler::new(layout);
    let usb = LaneId::new(1);
    let wifi = LaneId::new(2);
    scheduler.add_lane(usb, &LaneProfile::USB_ACCESSORY);
    scheduler.add_lane(wifi, &LaneProfile::WIFI_STREAM);

    let first = scheduler.next_assignment(usb, 0).unwrap();
    let stalled = scheduler.detect_stalls(10_000_000);
    assert_eq!(stalled, vec![(first.index, usb)]);
    assert!(scheduler.next_assignment(usb, 10_000_000).is_none());
    assert_eq!(
        scheduler.next_assignment(wifi, 10_000_000).unwrap().index,
        first.index
    );
    let usb_stats = |scheduler: &ChunkScheduler| {
        scheduler
            .lane_stats()
            .find(|stats| stats.lane == usb)
            .unwrap()
    };
    assert!(usb_stats(&scheduler).suspect);
    scheduler.observe_rtt(usb, 500);
    assert!(!usb_stats(&scheduler).suspect);
    assert!(
        usb_stats(&scheduler).bandwidth_kbps < 1_000,
        "the stall caps the estimate, so the tail guard keeps USB off for now"
    );
}

#[test]
fn only_the_fastest_lane_of_a_radio_takes_bulk() {
    let layout = ChunkLayout::for_len(16 * MIB).unwrap();
    let mut scheduler = ChunkScheduler::new(layout);
    scheduler.add_lane(LaneId::new(1), &LaneProfile::WIFI_STREAM);
    scheduler.add_lane(LaneId::new(2), &LaneProfile::WIFI_DIRECT_STREAM);
    assert!(scheduler.next_assignment(LaneId::new(2), 0).is_none());
    assert!(scheduler.next_assignment(LaneId::new(1), 0).is_some());
}

#[test]
fn the_tail_is_duplicated_onto_a_faster_idle_lane() {
    let layout = ChunkLayout::for_len(2 * 64 * 1024).unwrap();
    let mut scheduler = ChunkScheduler::new(layout);
    let slow = LaneId::new(1);
    let fast = LaneId::new(2);
    scheduler.add_lane(slow, &LaneProfile::BLUETOOTH_RFCOMM);
    scheduler.add_lane(fast, &LaneProfile::USB_ACCESSORY);
    let held = scheduler.next_assignment(fast, 0).unwrap();
    let other = scheduler.next_assignment(fast, 0);
    assert!(other.is_none(), "an unmeasured lane holds one chunk");
    scheduler.on_delivered(held.index, fast, 2_000);
    let second = scheduler.next_assignment(fast, 2_000).unwrap();
    assert!(!second.duplicate);
    let copy = scheduler.next_assignment(slow, 2_000);
    assert!(copy.is_none(), "Bluetooth would finish later than USB");
}

#[test]
fn the_probe_parks_a_lane_after_two_harmful_windows() {
    let lane = LaneId::new(3);
    let mut probe = MarginalContributionProbe::new(0);
    let mut delivered = 0;
    let mut now = 0;
    let mut parked = false;
    for _ in 0..200 {
        now += 100_000;
        delivered += if probe.is_measuring() { 2_000 } else { 1_000 };
        if let ProbeAction::Park(parked_lane) = probe.poll(now, delivered, Some(lane)) {
            assert_eq!(parked_lane, lane);
            parked = true;
            break;
        }
    }
    assert!(parked);
}
